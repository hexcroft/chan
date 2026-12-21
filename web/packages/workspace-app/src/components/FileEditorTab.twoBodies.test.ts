// @vitest-environment jsdom
//
// Two bodies of one pumped tab mounted at once, as while a move's old body is
// still up beside the new one, each with its own editor over the tab's one
// hub. Input that only the body registered first holds, or that a view of the
// hub holds where no body's own check looks (a composition), counts for the
// whole tab: the hold and the pending check read every body, and a move's
// close and a local close keep the tab while any of it is unread.

import { EditorView } from "@codemirror/view";
import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

/// Runs `fire` once, at the first read of a tab's frozen state after it is armed: a body's hold asks that first, so input placed then is in the DOM, unread, when the hold looks.
const hook = vi.hoisted(() => ({ armed: false, fire: null as (() => void) | null, fired: 0 }));

vi.mock("../state/caretIndex");
vi.mock("../state/closeBarrier.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/closeBarrier.svelte")>();
  return {
    ...actual,
    isLifetimeFrozen: (lifetime: string) => {
      if (hook.armed && hook.fire !== null) {
        hook.armed = false;
        hook.fired += 1;
        hook.fire();
      }
      return actual.isLifetimeFrozen(lifetime);
    },
  };
});

import FileEditorTab from "./FileEditorTab.svelte";
import { blank, goLive, installDocSockets, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import {
  beginLocalClose,
  checkLocalClose,
  drainLocalClose,
  finishLocalClose,
  recordLocalConsent,
  resetClosePreflightForTests,
} from "../state/closePreflight.svelte";
import { setNotifyHandler } from "../state/notify.svelte";
import type { Mirror } from "../state/replica/mirror";
import { pumpFor, resetTabDocsForTests, tabDocFor } from "../state/tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeFileTabAfterMove,
  holdTabEdits,
  tabInputPending,
} from "../state/tabs.svelte";

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Element.prototype.scrollIntoView = () => {};
Object.defineProperty(window, "matchMedia", {
  configurable: true,
  value: (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent: () => false,
  }),
});

const TAB = "pumped-tab";
const STAYS = "a.md was not saved and stays in this window.";

const mounted: Array<Record<string, unknown>> = [];
const restores: Array<() => void> = [];
let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  notes = [];
  hook.armed = false;
  hook.fire = null;
  hook.fired = 0;
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
  hook.armed = false;
  hook.fire = null;
  for (const restore of restores.splice(0)) restore();
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  resetClosePreflightForTests();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

async function host(): Promise<void> {
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } }));
  await settle();
}

function hub(): Mirror {
  const doc = tabDocFor(TAB);
  if (doc === undefined || doc === "legacy") throw new Error("the tab holds no hub");
  return doc;
}

/// A pumped tab of "hello\n" whose socket is live, with two bodies mounted; the view of the body registered first.
async function twoBodies(): Promise<EditorView> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  await host();
  await host();
  const views = hub().views();
  expect(views).toHaveLength(2);
  return views[0]!;
}

/// An Enter that CodeMirror holds back on iOS until its own next turn: input of the view's that no drain reads.
function holdKey(view: EditorView): void {
  const input = (view as unknown as { inputState: Record<string, unknown> }).inputState;
  const prior = input.pendingIOSKey;
  input.pendingIOSKey = { key: "Enter", keyCode: 13, mods: {} };
  restores.push(() => (input.pendingIOSKey = prior));
}

/// A composition in progress in `view`, which only the hub's own reading of its views sees.
function compose(view: EditorView): void {
  Object.defineProperty(view, "composing", { configurable: true, get: () => true });
  restores.push(() => delete (view as unknown as { composing?: boolean }).composing);
}

/// Runs `p` to its end, moving the clock 100 ms at a time.
async function settleWithin(p: Promise<unknown>, limitMs = 5_000): Promise<void> {
  let done = false;
  void p.then(() => (done = true));
  for (let spent = 0; !done && spent < limitMs; spent += 100) await vi.advanceTimersByTimeAsync(100);
  await settle();
}

/// A local close of the tab, drained and consented to, then its capture check; the page is restored after.
async function localCheck(): Promise<string> {
  const close = beginLocalClose([readTab(TAB)!.tabLifetimeId], ["pane-test"], Date.now())!;
  try {
    const draining = drainLocalClose(close);
    await vi.advanceTimersByTimeAsync(1);
    const reading = await draining;
    expect(reading).not.toBeNull();
    recordLocalConsent(close, reading!);
    return checkLocalClose(close, { needStored: false }).kind;
  } finally {
    finishLocalClose(close, "restored");
    await settle();
  }
}

describe("two bodies of one pumped tab", () => {
  test("a key the first body holds counts for the tab: the hub, the pending check and the hold all see it", async () => {
    const first = await twoBodies();
    holdKey(first);

    expect({ busy: hub().busy(), pending: tabInputPending(TAB), held: holdTabEdits(TAB) }).toEqual({ busy: true, pending: true, held: true });
  });

  test("a move's close keeps the tab while the first body holds a key it has not read", async () => {
    const first = await twoBodies();
    holdKey(first);

    await settleWithin(closeFileTabAfterMove("pane-test", TAB));

    expect({ open: readTab(TAB) !== undefined, note: notes.at(-1) }).toEqual({ open: true, note: STAYS });
  });

  test("a move's close keeps the tab while a view of its hub composes", async () => {
    const first = await twoBodies();
    compose(first);

    await settleWithin(closeFileTabAfterMove("pane-test", TAB));

    expect({ open: readTab(TAB) !== undefined, note: notes.at(-1) }).toEqual({ open: true, note: STAYS });
  });

  test("a move's close reads input that reaches the first body as the wait ends, and keeps the tab", async () => {
    const first = await twoBodies();
    const tabHub = hub();
    const pump = pumpFor(TAB)!;
    const wait = pump.whenSettled.bind(pump);
    pump.whenSettled = async (deadline, signal) => {
      const end = await wait(deadline, signal);
      hook.armed = true;
      return end;
    };
    hook.fire = () => first.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));

    await settleWithin(closeFileTabAfterMove("pane-test", TAB));

    expect({ fired: hook.fired, open: readTab(TAB) !== undefined, note: notes.at(-1), text: tabHub.text() })
      .toEqual({ fired: 1, open: true, note: STAYS, text: "helloX\n" });
  });

  test("a local close answers input while the first body holds a key it has not read", async () => {
    const first = await twoBodies();
    holdKey(first);

    expect(await localCheck()).toBe("input");
  });

  test("a local close answers input while a view of its hub composes", async () => {
    const first = await twoBodies();
    compose(first);

    expect(await localCheck()).toBe("input");
  });

  test("a local close checked again behind its own barrier answers input once a view of its hub composes", async () => {
    const first = await twoBodies();
    const close = beginLocalClose([readTab(TAB)!.tabLifetimeId], ["pane-test"], Date.now())!;
    try {
      const draining = drainLocalClose(close);
      await vi.advanceTimersByTimeAsync(1);
      recordLocalConsent(close, (await draining)!);
      const quiet = checkLocalClose(close, { needStored: false }).kind;
      compose(first);

      expect({ quiet, again: checkLocalClose(close, { needStored: false }).kind }).toEqual({ quiet: "ok", again: "input" });
    } finally {
      finishLocalClose(close, "restored");
      await settle();
    }
  });

  // A guard: with nothing unread in either body, the same close checks ok.
  test("a local close of two quiet bodies checks ok", async () => {
    await twoBodies();

    expect(await localCheck()).toBe("ok");
  });
});
