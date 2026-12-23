// @vitest-environment jsdom
//
// FileEditorTab saying what its recovery copy is, mounted over the in-memory
// demo workspace with the registry and the offers installed as the app root
// installs them: the warning a copy that is not kept shows on its own,
// whatever else the tab shows; the first-attach banner's sentence while no
// stored copy proves the tab's text; and the banner that offers another page
// load's copy, with Restore and Discard acting on it.
//
// A live-synced tab says a copy that is not kept on the same warning line, beside its own banner, and a copy that is kept never makes its edits read saved.
//
// The page's lock manager is one window of a FakeLockManager, installed
// before the registry loads, which takes it at load. A copy another load
// left is planted as that load wrote it.

import { vi } from "vitest";

await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  (globalThis as { __recoveryLocks?: unknown }).__recoveryLocks = manager;
  Object.defineProperty(globalThis.navigator, "locks", { value: manager.client("this-window"), configurable: true });
});

import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import { pushFailed } from "../__tests__/replicaPump";
import { blank, goLive, installDocSocketsOver, lastDocSocket, load } from "../__tests__/replicaSync";
import { fileTab } from "../__tests__/tabs";
import { FakeLockManager, settleLocks } from "../__tests__/fakeLocks";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { demoSocketFactory } from "../demo/socket";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { copyKey, encodeCopy } from "../state/recoveryCodec";
import { copyStatus, installRecoveryCopies, storeCopyNow } from "../state/recoveryCopies.svelte";
import { installRecoveryOffers } from "../state/recoveryOffers.svelte";
import { refreshWorkspace, teardown } from "../state/store.svelte";
import { pumpBindingOf, resetTabDocsForTests } from "../state/tabDocs.svelte";
import { holdsUnsavedText, layout, setTabContentByPerson, type FileTab, type LeafNode } from "../state/tabs.svelte";
import { workspace } from "../state/workspace.svelte";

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

const manager = (globalThis as { __recoveryLocks?: FakeLockManager }).__recoveryLocks!;
const PANE = "recovery-pane";
const PATH = "notes/plan.md";
const DISK = "# Plan\n";
const QUOTA = "Recovery copy not kept: this device's storage is full.";
const NO_COPY = "No recovery copy is available.";

const mounted: Array<Record<string, unknown>> = [];
const stops: Array<() => void> = [];
let timers: TimerTrack;
let refuse = false;
/// Device storage refuses every spent record while this holds.
let refuseSpent = false;

beforeEach(async () => {
  timers = trackTimers();
  installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
    files: [{ path: PATH, kind: "document", size: DISK.length, mtime: 100, content: DISK }],
  });
  await refreshWorkspace();
  localStorage.clear();
  localStorage.setItem("chan.docsync", "0");
  refuse = false;
  refuseSpent = false;
  const realSet = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (refuse && key.startsWith("chan:recovery:")) throw new DOMException("full", "QuotaExceededError");
    if (refuseSpent && key.startsWith("chan:recovery-spent:")) throw new DOMException("full", "QuotaExceededError");
    realSet.call(this, key, value);
  });
});

afterEach(async () => {
  refuse = false;
  for (const app of mounted.splice(0)) unmount(app);
  for (const stop of stops.splice(0).reverse()) stop();
  document.body.innerHTML = "";
  await settle();
  teardown();
  resetTabDocsForTests();
  uninstallDemoWorkspace();
  timers.release();
  localStorage.clear();
  vi.restoreAllMocks();
});

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await settleLocks(10);
    await new Promise((r) => setTimeout(r, 0));
  }
}

/// Installs the registry and the offers, as App.svelte does once.
function install(): void {
  stops.push(installRecoveryCopies());
  stops.push(installRecoveryOffers());
}

/// Seats `seed` alone in a pane and mounts its body.
async function host(seed: FileTab): Promise<{ target: HTMLElement; tab: FileTab }> {
  layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: [seed], activeTabId: seed.id } };
  layout.rootId = PANE;
  layout.activePaneId = PANE;
  const tab = (layout.nodes[PANE] as LeafNode).tabs[0] as FileTab;
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab, active: true, focused: false } }));
  await settle();
  return { target, tab };
}

function warning(target: HTMLElement): { text: string; role: string | null; inToolbar: boolean } | null {
  const el = target.querySelector<HTMLElement>(".copy-warning");
  return el ? { text: el.textContent?.trim() ?? "", role: el.getAttribute("role"), inToolbar: el.closest(".editor-toolbar") !== null } : null;
}

/// A copy another page load left for PATH under its protected key, its
/// writer gone, carrying the numbered edits `lineage` names.
function plantGone(id: string, text: string, lineage: Array<{ id: string; upTo: number }> = []): string {
  const path = { root: workspace.info!.root, draft: false, part: PATH };
  const key = copyKey(path, id, null);
  localStorage.setItem(key, encodeCopy({
    format: 2, kind: "text", ...path, id, history: `h-${id}`, gen: 1, preds: [], writtenAt: Date.now(),
    lock: true, lineage, unverifiedLost: [], text,
  }));
  return key;
}

/// The side of an answered question its answer did not keep, as the answering page stored it: unprotected, written at `writtenAt`.
function plantAlternative(id: string, text: string, writtenAt: number): string {
  const path = { root: workspace.info!.root, draft: false, part: PATH };
  const key = copyKey(path, id, 1);
  localStorage.setItem(key, encodeCopy({
    format: 2, kind: "not-chosen", ...path, id, history: `h-${id}`, gen: 1, preds: [], writtenAt,
    lock: false, lineage: [], unverifiedLost: [], text,
  }));
  return key;
}

function bannerText(target: HTMLElement): string | null {
  return banner(target)?.querySelector(".recovery-banner-text")?.textContent?.trim() ?? null;
}

function banner(target: HTMLElement): HTMLElement | null {
  return [...target.querySelectorAll<HTMLElement>(".recovery-banner")].find((b) => b.querySelector(".recovery-banner-restore")?.textContent?.includes("Restore")) ?? null;
}

describe("the warning", () => {
  test.each([
    ["missing", { fileMissing: { path: PATH, fragment: null } }, (t: HTMLElement) => t.querySelector(".missing-toolbar") !== null],
    ["loading", { loading: true }, (t: HTMLElement) => t.querySelector(".loading-toolbar") !== null],
    ["a load error", { error: "The file could not be read." }, (t: HTMLElement) => t.querySelector(".editor-toolbar .error")?.textContent === "The file could not be read."],
    ["a save line", { saveError: "Save failed: the disk is full." }, (t: HTMLElement) => (t.querySelector(".editor-toolbar .error")?.textContent ?? "").includes("Save failed: the disk is full.")],
  ] as const)("renders with role status beside the tab's %s state", async (_name, state, shows) => {
    install();
    refuse = true;
    const { target, tab } = await host(fileTab({ id: "w1", path: PATH, content: "unsaved text", saved: DISK, ...state }));
    storeCopyNow(tab.tabLifetimeId);
    flushSync();

    expect({ state: shows(target), warning: warning(target) }).toEqual({
      state: true, warning: { text: QUOTA, role: "status", inToolbar: false },
    });
  });

  test("goes once a write is kept", async () => {
    install();
    refuse = true;
    const { target, tab } = await host(fileTab({ id: "w1", path: PATH, content: "unsaved text", saved: DISK }));
    storeCopyNow(tab.tabLifetimeId);
    flushSync();
    const shown = warning(target)?.text;
    refuse = false;
    storeCopyNow(tab.tabLifetimeId);
    flushSync();

    expect({ shown, after: warning(target) }).toEqual({ shown: QUOTA, after: null });
  });
});

describe("a live-synced tab whose edit the server could not record", () => {
  test("says a copy the store refuses on the warning line beside its banner, and once a write is kept the line goes and the tab still reads unsaved", async () => {
    install();
    localStorage.removeItem("chan.docsync");
    installDocSocketsOver(demoSocketFactory);
    const { target, tab } = await host(blank("p1", PATH));
    await load("p1", DISK);
    await settle();
    expect(pumpBindingOf(tab) !== null, "the load bound a pump").toBe(true);
    goLive();
    expect(setTabContentByPerson(tab, `${DISK}mine\n`)).toBe("applied");
    await settle();
    lastDocSocket().deliver(pushFailed(1, "quota"));
    await settle();
    refuse = true;
    storeCopyNow(tab.tabLifetimeId);
    flushSync();
    const refused = { banner: target.querySelector(".recovery-banner") !== null, warning: warning(target), noCopy: target.textContent!.includes(NO_COPY) };
    refuse = false;
    const kept = storeCopyNow(tab.tabLifetimeId);
    flushSync();

    expect({ refused, kept: kept.stored, warning: warning(target), banner: target.querySelector(".recovery-banner") !== null, unsaved: holdsUnsavedText(tab) }).toEqual({
      refused: { banner: true, warning: { text: QUOTA, role: "status", inToolbar: false }, noCopy: false },
      kept: true,
      warning: null,
      banner: true,
      unsaved: true,
    });
  });
});

describe("the first-attach banner", () => {
  const held = { state: "attached", peers: 0, firstAttachChoice: true, choiceReason: "first_attach" } as const;

  test("says no recovery copy is available while the workspace root has not arrived, and stops once storeCopyNow proves the copy", async () => {
    install();
    const root = workspace.info;
    workspace.info = null;
    const { target, tab } = await host(fileTab({ id: "c1", path: PATH, content: "local text", saved: DISK, doc: { ...held } }));
    const pending = { sentence: target.textContent!.includes(NO_COPY), status: copyStatus(tab.tabLifetimeId) };
    workspace.info = root;
    const proved = storeCopyNow(tab.tabLifetimeId);
    flushSync();

    expect({
      pending: { sentence: pending.sentence, needed: pending.status.needed, proved: pending.status.proved, pending: pending.status.pending, failure: pending.status.failure },
      proved: proved.stored,
      sentence: target.textContent!.includes(NO_COPY),
    }).toEqual({
      pending: { sentence: true, needed: true, proved: false, pending: true, failure: null },
      proved: true,
      sentence: false,
    });
  });

  test("says so while the store refuses the copy, beside the warning, and stops once a write is kept", async () => {
    install();
    refuse = true;
    const { target, tab } = await host(fileTab({ id: "c1", path: PATH, content: DISK, saved: DISK, doc: { ...held } }));
    storeCopyNow(tab.tabLifetimeId);
    flushSync();
    const refused = { sentence: target.textContent!.includes(NO_COPY), warning: warning(target)?.text };
    refuse = false;
    storeCopyNow(tab.tabLifetimeId);
    flushSync();

    expect({ refused, sentence: target.textContent!.includes(NO_COPY), warning: warning(target) }).toEqual({
      refused: { sentence: true, warning: QUOTA }, sentence: false, warning: null,
    });
  });
});

describe("the offer of another load's copy", () => {
  test("shows with its writer gone, and Restore puts its text in the tab and removes it once the tab's copy is kept", async () => {
    const key = plantGone("gone1", "# Plan\n\ntheir words\n");
    install();
    const { target, tab } = await host(fileTab({ id: "o1", path: PATH, content: DISK, saved: DISK }));
    const offered = banner(target)?.querySelector(".recovery-banner-text")?.textContent?.trim();
    banner(target)!.querySelector<HTMLButtonElement>(".recovery-banner-restore")!.click();
    await settle();

    expect({
      offered,
      content: tab.content,
      gone: localStorage.getItem(key),
      banner: banner(target),
      stored: copyStatus(tab.tabLifetimeId).stored,
      holder: manager.holder("chan:copy:gone1"),
    }).toEqual({
      offered: "A recovery copy from an earlier page load differs from this file. Restoring replaces this editor's text and may overwrite other people's edits when it syncs.",
      content: "# Plan\n\ntheir words\n",
      gone: null,
      banner: null,
      stored: true,
      holder: null,
    });
  });

  test("Discard removes the copy and keeps the tab's text", async () => {
    const key = plantGone("gone2", "# Plan\n\ntheir words\n");
    install();
    const { target, tab } = await host(fileTab({ id: "o1", path: PATH, content: DISK, saved: DISK }));
    const shown = banner(target) !== null;
    const discard = [...banner(target)!.querySelectorAll<HTMLButtonElement>("button")].find((b) => b.textContent?.trim() === "Discard recovery copy")!;
    discard.click();
    await settle();

    expect({ shown, content: tab.content, gone: localStorage.getItem(key), banner: banner(target), holder: manager.holder("chan:copy:gone2") }).toEqual({
      shown: true, content: DISK, gone: null, banner: null, holder: null,
    });
  });

  test("a live writer's copy shows no banner until its window goes", async () => {
    const live = manager.client("writer");
    void live.request("chan:copy:live1", () => new Promise<void>(() => {}));
    plantGone("live1", "# Plan\n\ntheir words\n");
    install();
    const { target } = await host(fileTab({ id: "o1", path: PATH, content: DISK, saved: DISK }));
    const whileAlive = banner(target) !== null;
    manager.kill("writer");
    await settle();

    expect({ whileAlive, after: banner(target) !== null }).toEqual({ whileAlive: false, after: true });
  });
});

describe("the offer of a text an answer did not choose", () => {
  const DAY = 24 * 60 * 60 * 1000;

  test("is worded as that text, kept on this device for seven days, and one older than that is gone at load", async () => {
    const old = plantAlternative("alt-old", "# Plan\n\nolder words\n", Date.now() - 8 * DAY);
    plantAlternative("alt-new", "# Plan\n\nother words\n", Date.now() - DAY);
    install();
    const { target } = await host(fileTab({ id: "o1", path: PATH, content: DISK, saved: DISK }));

    expect({ offered: bannerText(target), old: localStorage.getItem(old) }).toEqual({
      offered: "This is the text you did not choose when a tab of this file asked which text to keep. It stays on this device for seven days. Restoring replaces this editor's text and may overwrite other people's edits when it syncs.",
      old: null,
    });
  });
});

describe("a Restore that is refused", () => {
  test("for edits it carries that no record could be kept for says why, and the offer stays", async () => {
    const key = plantGone("gone3", "# Plan\n\ntheir words\n", [{ id: "gone3", upTo: 2 }]);
    refuseSpent = true;
    install();
    const { target, tab } = await host(fileTab({ id: "o1", path: PATH, content: DISK, saved: DISK }));
    banner(target)?.querySelector<HTMLButtonElement>(".recovery-banner-restore")?.click();
    await settle();

    expect({ said: bannerText(target), content: tab.content, kept: localStorage.getItem(key) !== null }).toEqual({
      said: "This browser could not record what it needs before Restore, or this tab cannot take a new edit yet. The copy stays; try again in a moment.",
      content: DISK,
      kept: true,
    });
  });
});
