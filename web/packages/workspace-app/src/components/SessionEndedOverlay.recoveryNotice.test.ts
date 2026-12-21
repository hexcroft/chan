// @vitest-environment jsdom
//
// The session-ended cover's Tab ring. The cover holds the keyboard on its
// one button, and Tab never leaves the cover for the dead page behind it.
// The recovery notice of a close nobody knows the end of paints over this
// cover, and by then its Copy text and Download are the only way a tab's
// text leaves the page, so while the notice shows Tab walks from the
// cover's button through the notice's buttons and back round, and back the
// other way with Shift. With no notice the ring is the cover's button
// alone.
//
// A fake desktop answers each invoke; the real tabs, recovery copies, close
// controller, session-ended cover and close prompt run on one simulated
// page. jsdom applies no component stylesheet, so each surface is mounted
// in the layer its stylesheet sets.

import type { Component } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred, fakeHost, microtasks, type Deferred, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab } from "../state/tabs.svelte";

type Controller = typeof import("../state/closePreflight.svelte");
type Confirm = typeof import("../state/closeConfirm.svelte");
type Store = typeof import("../state/store.svelte");
type Lifecycle = typeof import("../state/windowLifecycle.svelte");
type Client = typeof import("../state/clientSession.svelte");

const SAVED = "saved\n";

/// How the session ended, with the button its cover shows.
const endings = [
  ["closed by the session leader", "Close window"],
  ["detached", "Reconnect"],
] as const;
type Ending = (typeof endings)[number][0];

let manager: FakeLockManager;
let host: FakeHost;
let unmounts: Array<() => void> = [];
let loaded: { cp: Controller; store: Store; lifecycle: Lifecycle; client: Client } | null = null;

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
    loaded.lifecycle.__resetWindowLifecycle();
    loaded.client.clientSession.detached = false;
    for (const cover of loaded.store.raisedCoverKeys()) loaded.store.setCoverBlocking(cover as never, false);
    loaded = null;
  }
  host?.remove();
  closePages();
  document.body.replaceChildren();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface Booted {
  p: Page;
  cp: Controller;
  confirm: Confirm;
  store: Store;
  lifecycle: Lifecycle;
  client: Client;
  /// The desktop's held answer to the close.
  gate: { calls: Array<Record<string, unknown>>; answer: Deferred<unknown> };
}

/// One page with a tab holding an unsaved edit, a desktop with the close
/// preflight, the controller started, and the session-ended cover and the
/// close prompt mounted in the layers their stylesheets set.
async function boot(): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: "notes/n1.md", content: "unsaved one", saved: SAVED }) as FileTab]);
  p.flush();
  host = fakeHost();
  host.answer("prepare_window_close", () => ({
    id: "dec-1",
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "departing",
  }));
  const gate = { calls: [] as Array<Record<string, unknown>>, answer: deferred<unknown>() };
  host.answer("answer_window_close", (args) => {
    gate.calls.push(args as Record<string, unknown>);
    return gate.answer.promise;
  });
  const cp = (await import("../state/closePreflight.svelte")) as Controller;
  const confirm = (await import("../state/closeConfirm.svelte")) as Confirm;
  const store = (await import("../state/store.svelte")) as Store;
  const lifecycle = (await import("../state/windowLifecycle.svelte")) as Lifecycle;
  const client = (await import("../state/clientSession.svelte")) as Client;
  const { default: Prompt } = await import("./CloseConfirmOverlay.svelte");
  const { default: Cover } = await import("./SessionEndedOverlay.svelte");
  loaded = { cp, store, lifecycle, client };
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  layered(p, Cover, 30001);
  layered(p, Prompt, 30002);
  const b: Booted = { p, cp, confirm, store, lifecycle, client, gate };
  await settled(b);
  return b;
}

/// A surface mounted in a layer of its own, the one its stylesheet sets.
function layered(p: Page, component: Component, zIndex: number): void {
  const target = document.body.appendChild(document.createElement("div"));
  target.style.position = "fixed";
  target.style.zIndex = String(zIndex);
  const view = p.svelte.mount(component, { target });
  unmounts.push(() => void p.svelte.unmount(view));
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
/// inert and its notice shows.
async function inert(b: Booted): Promise<void> {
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
}

/// The session ends as `ending` says, and its cover is up over the window.
async function end(b: Booted, ending: Ending): Promise<void> {
  if (ending === "detached") b.client.clientSession.detached = true;
  else b.lifecycle.markWindowDiscarded();
  await settled(b);
  expect(document.querySelector('[data-cover="session-ended"]'), "the session-ended cover is up").not.toBeNull();
  expect(b.store.raisedCoverKeys(), "and blocks the window").toContain("session-ended");
}

/// A Tab on what holds the keyboard: what holds it afterwards, and whether
/// the key's own move was cancelled.
function tab(shift = false): { held: string; cancelled: boolean } {
  const at = document.activeElement as HTMLElement;
  const key = new KeyboardEvent("keydown", { key: "Tab", shiftKey: shift, bubbles: true, cancelable: true });
  at.dispatchEvent(key);
  return { held: held(), cancelled: key.defaultPrevented };
}

/// What holds the keyboard: a button by its label, or the page.
function held(): string {
  const at = document.activeElement as HTMLElement | null;
  if (at instanceof HTMLButtonElement) return at.textContent!.trim();
  return at === document.body ? "the page" : (at?.tagName ?? "nothing");
}

describe.each(endings)("the cover of a session %s", (ending, label) => {
  test("with the recovery notice of a close nobody knows the end of over it, Tab walks from its button to Copy text and Download and round, and back with Shift", async () => {
    const b = await boot();
    await inert(b);
    await end(b, ending);
    const start = held();
    const forward = [tab().held, tab().held, tab().held, tab().held];
    const backward = [tab(true).held, tab(true).held, tab(true).held];

    expect({ start, forward, backward }).toEqual({
      start: label,
      forward: ["Copy text", "Download", label, "Copy text"],
      backward: [label, "Download", "Copy text"],
    });
  });

  test("with no notice, Tab and Shift+Tab stay on its button and never move to the page behind", async () => {
    const b = await boot();
    await end(b, ending);
    const start = held();

    expect({ start, forward: tab(), backward: tab(true) }).toEqual({
      start: label,
      forward: { held: label, cancelled: true },
      backward: { held: label, cancelled: true },
    });
  });
});
