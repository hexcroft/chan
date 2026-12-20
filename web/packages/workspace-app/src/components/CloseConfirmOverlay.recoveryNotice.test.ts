// @vitest-environment jsdom
//
// The recovery notice of a close nobody knows the end of, while the window
// is reconnecting. The page has stopped writing, so the notice's Copy text
// and Download are the only way a tab's text leaves it, and a lost answer
// and a lost connection can come together. The notice rises to the prompt's
// layer, over the reconnect cover, and shares the keyboard with the cover
// under it: Tab walks from the cover's card and buttons into the notice's
// buttons and back round, the notice's buttons may hold the keyboard (which
// is what the window's key guard asks before it leaves them Enter and
// Space), and the cover does not take the keyboard back from them. Copy
// text and Download work as they do with the connection up. Under the
// screen lock, which paints over the notice, the notice takes no key. When
// the host restores the close while the cover is up, the cover's card takes
// the keyboard the notice's button held. With no cover up the notice is
// one more surface of the page: Tab keeps the page's order. The status
// line alone stays in its own band, under the covers.
//
// A fake desktop answers each invoke; the real tabs, recovery copies, close
// controller, reconnect cover and prompt run on one simulated page. jsdom
// applies no component stylesheet, so each surface is mounted in the layer
// its stylesheet sets, and the band's rise is read from the class that
// carries it.

import type { Component } from "svelte";
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";

import { deferred, fakeHost, microtasks, type Deferred, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { WsStatus } from "../api/client";
import type { FileTab } from "../state/tabs.svelte";

type Controller = typeof import("../state/closePreflight.svelte");
type Confirm = typeof import("../state/closeConfirm.svelte");
type Store = typeof import("../state/store.svelte");
type Health = typeof import("../state/connectionHealth.svelte");
type Owner = typeof import("../state/keyboardOwner.svelte");
type Barrier = typeof import("../state/closeBarrier.svelte");

const SAVED = "saved\n";

let manager: FakeLockManager;
let host: FakeHost;
let unmounts: Array<() => void> = [];
let nextDecision = 1;
let loaded: { cp: Controller; store: Store; health: Health } | null = null;

beforeEach(() => {
  vi.useFakeTimers();
  manager = new FakeLockManager();
  localStorage.clear();
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  for (const unmount of unmounts.splice(0)) unmount();
  if (loaded) {
    loaded.cp.resetClosePreflightForTests();
    for (const cover of loaded.store.raisedCoverKeys()) loaded.store.setCoverBlocking(cover as never, false);
    loaded.health.resetConnectionHealthForTests();
    loaded.store.ui.ws = "connecting";
    loaded.store.ui.disconnectBlocking = false;
    loaded = null;
  }
  host?.remove();
  closePages();
  document.body.replaceChildren();
  history.replaceState(null, "", "/");
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface Booted {
  p: Page;
  cp: Controller;
  confirm: Confirm;
  store: Store;
  health: Health;
  owner: Owner;
  barrier: Barrier;
  /// The mount of the close prompt and its notices, in their layer.
  notices: HTMLElement;
  /// The mount of the reconnect cover, in its layer.
  cover: HTMLElement;
  /// The desktop's held answer to the close.
  gate: { calls: Array<Record<string, unknown>>; answer: Deferred<unknown> };
}

/// One page with a tab holding an unsaved edit, a desktop with the close
/// preflight, the controller started, and the reconnect cover and the close
/// prompt mounted in the layers their stylesheets set. `library` is the
/// library the window belongs to: the reconnect cover offers its recovery
/// buttons only on a window of a devserver's.
async function boot(library: "local" | "devserver" = "local"): Promise<Booted> {
  if (library === "devserver") history.replaceState(null, "", "/?lib=lib-0a1b2c3d");
  const p = await openPage(manager, "a");
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: "notes/n1.md", content: "unsaved one", saved: SAVED }) as FileTab]);
  p.flush();
  host = fakeHost();
  host.answer("prepare_window_close", () => ({
    id: `dec-${nextDecision++}`,
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "departing",
  }));
  const cp = (await import("../state/closePreflight.svelte")) as Controller;
  const confirm = (await import("../state/closeConfirm.svelte")) as Confirm;
  const store = (await import("../state/store.svelte")) as Store;
  const health = (await import("../state/connectionHealth.svelte")) as Health;
  const owner = (await import("../state/keyboardOwner.svelte")) as Owner;
  const barrier = (await import("../state/closeBarrier.svelte")) as Barrier;
  const { default: Overlay } = await import("./CloseConfirmOverlay.svelte");
  const { default: Cover } = await import("./DisconnectOverlay.svelte");
  loaded = { cp, store, health };
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  const b: Booted = { p, cp, confirm, store, health, owner, barrier, notices: null!, cover: null!, gate: null! };
  holdClose(b);
  watchStatus(b, "open");
  b.cover = layered(p, Cover, 30000);
  b.notices = layered(p, Overlay, 30002);
  await settled(b);
  return b;
}

/// Hold the desktop's answer to the next close open, recording its call.
function holdClose(b: Booted): void {
  const gate = { calls: [] as Array<Record<string, unknown>>, answer: deferred<unknown>() };
  host.answer("answer_window_close", (args) => {
    gate.calls.push(args as Record<string, unknown>);
    return gate.answer.promise;
  });
  b.gate = gate;
}

/// A surface mounted in a layer of its own, the one its stylesheet sets.
function layered(p: Page, component: Component, zIndex: number): HTMLElement {
  const target = document.body.appendChild(document.createElement("div"));
  target.style.position = "fixed";
  target.style.zIndex = String(zIndex);
  const view = p.svelte.mount(component, { target });
  unmounts.push(() => void p.svelte.unmount(view));
  return target;
}

function watchStatus(b: Pick<Booted, "store" | "health">, status: WsStatus): void {
  b.store.ui.ws = status;
  b.health.setConnectionWatchStatus(status);
  if (status === "open") {
    b.health.watchConnectionProbe.pingSent();
    b.health.watchConnectionProbe.frameReceived();
    b.health.watchConnectionProbe.pongReceived();
  }
}

async function settled(b: Pick<Booted, "p">): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
  b.p.flush();
}

function button(label: string): HTMLButtonElement {
  const found = [...document.querySelectorAll<HTMLButtonElement>("button")].find((x) => x.textContent?.trim() === label);
  if (!found) throw new Error(`no ${label} button; the page shows ${[...document.querySelectorAll("button")].map((x) => x.textContent?.trim()).join(", ")}`);
  return found;
}

/// The close's final proof, then an answer nobody can read: the page is
/// inert and its notice shows. Returns the desktop's operation.
async function inert(b: Booted): Promise<string> {
  void b.confirm.uiCloseConfirm();
  await settled(b);
  button("Keep on this device and close").click();
  await settled(b);
  const call = b.gate.calls[0] as { decision: string; finalize: Record<string, unknown> };
  host.finalize({
    operationId: "op-1",
    requestId: "fin-1",
    documentId: b.cp.closeDocumentId(),
    action: "freeze_and_verify",
    reportRequestId: call.decision,
    intent: call.finalize.intent,
    disarmShortLease: true,
    leaseMs: 6000,
    deadHostBackstopMs: 180000,
    expectedDocumentEditRevision: call.finalize.expectedDocumentEditRevision,
    expectedProtectedTabLifetimeIds: call.finalize.expectedProtectedTabLifetimeIds,
    targets: call.finalize.targets,
  });
  await settled(b);
  b.gate.answer.resolve("indeterminate");
  await settled(b);
  expect(b.cp.closeView.phase, "the page is inert").toBe("inert");
  return "op-1";
}

/// The connection drops and, past its grace, the reconnect cover is up;
/// `actionsAfterMs` more and a devserver window's recovery buttons are too.
async function disconnect(b: Booted, actionsAfterMs = 0): Promise<HTMLElement> {
  watchStatus(b, "reconnecting");
  await settled(b);
  vi.advanceTimersByTime(600);
  await settled(b);
  if (actionsAfterMs > 0) {
    vi.advanceTimersByTime(actionsAfterMs);
    await settled(b);
  }
  const card = b.cover.querySelector<HTMLElement>('[data-cover="reconnect"]');
  expect(card, "the reconnect cover is up").not.toBeNull();
  expect(b.store.raisedCoverKeys(), "and blocks the window").toContain("reconnect");
  return card!;
}

function tab(shift = false): string {
  const at = document.activeElement as HTMLElement;
  at.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", shiftKey: shift, bubbles: true, cancelable: true }));
  return held();
}

/// What holds the keyboard: a button by its label, the cover's card, or the
/// page.
function held(): string {
  const at = document.activeElement as HTMLElement | null;
  if (at instanceof HTMLButtonElement) return at.textContent!.trim();
  if (at?.getAttribute("data-cover") === "reconnect") return "the cover's card";
  return at === document.body ? "the page" : (at?.tagName ?? "nothing");
}

describe("the recovery notice of a close nobody knows the end of, while the window is reconnecting", () => {
  test("Tab walks from the cover's card to Copy text and Download and round, and back with Shift", async () => {
    const b = await boot();
    await inert(b);
    await disconnect(b);
    const start = held();
    const forward = [tab(), tab(), tab()];
    const backward = [tab(true), tab(true)];

    expect({ start, forward, backward }).toEqual({
      start: "the cover's card",
      forward: ["Copy text", "Download", "Copy text"],
      backward: ["Download", "Copy text"],
    });
  });

  test("on a devserver's window Tab walks the cover's buttons, then the notice's, as one ring", async () => {
    const b = await boot("devserver");
    await inert(b);
    await disconnect(b, 8_000);
    const start = held();
    const forward = [tab(), tab(), tab(), tab(), tab()];
    const backward = [tab(true), tab(true)];

    expect({ start, forward, backward }).toEqual({
      start: "the cover's card",
      forward: ["Restart connection", "Abandon", "Copy text", "Download", "Restart connection"],
      backward: ["Download", "Copy text"],
    });
  });

  test("its buttons may hold the keyboard over the cover, and the cover leaves it with them as the window takes focus", async () => {
    const b = await boot();
    await inert(b);
    const card = await disconnect(b);
    const copy = button("Copy text");
    const download = button("Download");
    const may = { copy: b.owner.mayFocus(copy), download: b.owner.mayFocus(download), card: b.owner.mayFocus(card) };
    tab();
    window.dispatchEvent(new Event("focus"));
    await settled(b);

    expect({ may, held: held() }).toEqual({ may: { copy: true, download: true, card: false }, held: "Copy text" });
  });

  test("Copy text, reached by Tab, puts the tab's text on the clipboard", async () => {
    const b = await boot();
    await inert(b);
    await disconnect(b);
    tab();
    (document.activeElement as HTMLButtonElement).click();
    await settled(b);

    expect({
      clipboard: host.sent("write_clipboard_text"),
      note: b.notices.querySelector(".inert-notice .note")?.textContent?.trim(),
      phase: b.cp.closeView.phase,
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({
      clipboard: [{ text: "unsaved one" }],
      note: "Copied the text of n1.md.",
      phase: "inert",
      frozen: true,
    });
  });

  test("Download, reached by Tab, hands the tab's text over as a file named for it", async () => {
    const b = await boot();
    const blobs: Blob[] = [];
    const names: string[] = [];
    // jsdom has no object URLs: the download's blob is read where the page
    // hands it to the browser.
    const urls = URL as unknown as Record<"createObjectURL" | "revokeObjectURL", unknown>;
    const had = { createObjectURL: urls.createObjectURL, revokeObjectURL: urls.revokeObjectURL };
    urls.createObjectURL = (blob: Blob) => (blobs.push(blob), "blob:recovery");
    urls.revokeObjectURL = () => {};
    onTestFinished(() => {
      Object.assign(urls, had);
    });
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (this: HTMLAnchorElement) {
      names.push(this.download);
    });
    await inert(b);
    await disconnect(b);
    tab();
    tab();
    (document.activeElement as HTMLButtonElement).click();
    await settled(b);

    expect({ names, text: await blobs[0]?.text(), phase: b.cp.closeView.phase }).toEqual({
      names: ["n1.md"],
      text: "unsaved one",
      phase: "inert",
    });
  });

  test("under the screen lock, which paints over it, its buttons take no key", async () => {
    const b = await boot();
    await inert(b);
    await disconnect(b);
    tab();
    const before = held();
    // The lock's root at its layer, over the notice's.
    const lock = document.body.appendChild(document.createElement("div"));
    lock.setAttribute(b.store.COVER_ROOT_ATTR, "screensaver");
    lock.style.position = "fixed";
    lock.style.zIndex = "39000";
    b.store.setCoverBlocking("screensaver", true);
    const may = b.owner.mayFocus(button("Copy text"));
    const afterTab = tab();

    expect({ before, may, afterTab }).toEqual({ before: "Copy text", may: false, afterTab: "Copy text" });
  });

  test("when the host restores the close under the cover, the cover's card takes the keyboard the notice held", async () => {
    const b = await boot();
    const op = await inert(b);
    await disconnect(b);
    tab();
    const before = held();
    host.finalize({ operationId: op, requestId: "fin-2", documentId: b.cp.closeDocumentId(), action: "resume_and_restore" });
    await settled(b);

    expect({ before, phase: b.cp.closeView.phase, notice: b.notices.querySelector(".inert-notice"), held: held() }).toEqual({
      before: "Copy text",
      phase: "idle",
      notice: null,
      held: "the cover's card",
    });
  });
});

describe("the recovery notice with the connection up", () => {
  test("leaves Tab on its buttons to the page's own order", async () => {
    const b = await boot();
    await inert(b);
    const copy = button("Copy text");
    copy.focus();
    const key = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    copy.dispatchEvent(key);

    expect({ cancelled: key.defaultPrevented, held: held(), may: b.owner.mayFocus(copy) }).toEqual({
      cancelled: false,
      held: "Copy text",
      may: true,
    });
  });
});

describe("the band of the close's notices", () => {
  test("rises over the covers with the recovery notice in it, and stays under them with the status line alone", async () => {
    const b = await boot();
    void b.confirm.uiCloseConfirm();
    await settled(b);
    button("Keep on this device and close").click();
    await settled(b);
    b.gate.answer.resolve("stale");
    await settled(b);
    const statusOnly = {
      status: b.notices.querySelector(".close-status .status-text")?.textContent?.trim(),
      rises: b.notices.querySelector(".close-notices")?.classList.contains("recovery"),
    };
    holdClose(b);
    await inert(b);

    expect({
      statusOnly,
      withNotice: b.notices.querySelector(".close-notices")?.classList.contains("recovery"),
      owner: b.notices.querySelector(".inert-notice")?.getAttribute(b.owner.KEYBOARD_OWNER_ATTR),
    }).toEqual({
      statusOnly: { status: "Window changed; close it again to confirm.", rises: false },
      withNotice: true,
      owner: b.owner.CLOSE_RECOVERY_TAG,
    });
  });
});
