// @vitest-environment jsdom
//
// The app's window close on a desktop with the close preflight. Mounted,
// the app registers its page with the desktop and answers the desktop's
// requests, and lets go when unmounted. The title bar's close sends the
// tabs' edits only in the close's own drain and asks the window's
// question, which names the tabs at risk. A window whose desktop the page
// could not read is never discarded by the title bar's close, even empty:
// the page sends no DELETE for its session and the close is refused with a
// status line. Closing the last pane of the window is the window's close
// alone, asked as the title bar's close asks, with no pane question before
// or after it. The terminal exit the app asks about at its boot, with none
// pending, says nothing.
//
// A fake desktop answers each invoke; the real app runs over the in-memory
// demo transport, and over a recorded one where a test reads the requests
// the page sends.

import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("./terminal/backend", async (original) =>
  (await import("./__tests__/ghosttyTab")).ghosttyBackendModule(original));

import { fakeHost, PREFLIGHT_COMMANDS, type FakeHost } from "./__tests__/closePreflightHost";
import { hostCommand, mountApp, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { json, recordRequests } from "./__tests__/fetch";
import { seatedGhostty } from "./__tests__/ghosttyTab";
import { fileTab, resetLayout, terminalTab } from "./__tests__/tabs";
import { api } from "./api/client";
import { resetHostVocabularyForTests } from "./api/nativeVocabulary";
import { resolveCloseConfirm } from "./state/closeConfirm.svelte";
import { UNCONFIRMED_SENTENCE } from "./state/closePreflightQuestion";
import { resolveConfirm } from "./state/confirm.svelte";
import { hasAnyTab, registerPendingEditFlush } from "./state/tabs.svelte";
import { __testResetSessionDiscarded, __testResetSessionWrites, closeEmptiedWindow, ui } from "./state/store.svelte";

stubAppEnvironment();

let host: FakeHost;
let nextDecision = 1;

function decision(over: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: `dec-${nextDecision++}`,
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "departing",
    ...over,
  };
}

async function boot(commands?: string[] | null, over: Record<string, unknown> = {}): Promise<void> {
  resetHostVocabularyForTests();
  host = fakeHost(commands === undefined ? {} : { commands });
  host.answer("prepare_window_close", (args) =>
    (args as { terminalExit?: boolean }).terminalExit ? null : decision(over),
  );
  await mountApp();
  await drain();
}

async function drain(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) await settle();
}

afterEach(async () => {
  resolveCloseConfirm("cancel");
  resolveConfirm(false);
  ui.disconnectBlocking = false;
  await unmountApp();
  const cp = await import("./state/closePreflight.svelte");
  cp.resetClosePreflightForTests();
  host?.remove();
  resetHostVocabularyForTests();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  vi.restoreAllMocks();
});

function labels(): string[] {
  return [...document.querySelectorAll<HTMLButtonElement>('[role="alertdialog"] .actions button')].map((x) => x.textContent!.trim());
}

function hostRequest(): void {
  host.request({
    requestId: `req-${nextDecision++}`,
    documentId: (host.sent("close_preflight_register").at(-1) as { documentId?: string } | undefined)?.documentId ?? "none",
    action: "quit",
    mode: "report_only",
    drainMs: 2000,
    activeTransfer: "none",
  });
}

describe("the app on a desktop with the close preflight", () => {
  test("registers its page once mounted, answers the desktop's requests, and lets go when unmounted", async () => {
    await boot();
    const registered = host.sent("close_preflight_register").length > 0;
    hostRequest();
    await drain();
    const acked = host.sent("close_preflight_ack").length;
    const documentId = (host.sent("close_preflight_register").at(-1) as { documentId: string }).documentId;
    await unmountApp();
    host.request({ requestId: "after", documentId, action: "quit", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await drain();

    expect({ registered, acked, ackedAfter: host.sent("close_preflight_ack").length }).toEqual({ registered: true, acked: 1, ackedAfter: 1 });
  });

  test("asks at its boot about a terminal exit and, with none pending, says nothing", async () => {
    await boot();

    expect({
      exits: host.sent("prepare_window_close").map((a) => (a as { terminalExit?: boolean }).terminalExit),
      status: document.querySelector(".close-status")?.textContent?.trim() ?? null,
      prompt: document.querySelector('[role="alertdialog"]'),
    }).toEqual({ exits: [true], status: null, prompt: null });
  });

  test("the title bar's close sends the tabs' edits only in its own drain, then asks with the tabs at risk", async () => {
    await boot();
    resetLayout([fileTab({ id: "t1", path: "README.md", content: "edited, not saved", saved: "hello" })]);
    await drain();
    const edits: string[] = [];
    const stop = registerPendingEditFlush("t1", { send: () => void edits.push("send"), hold: () => (edits.push("hold"), false) });
    hostCommand("app.window.confirmClose");
    // The drain waits on the tab's live session, within its 2000 ms.
    await vi.waitFor(() => expect(labels().length).toBeGreaterThan(0), { timeout: 4000 });
    stop();

    expect({
      edits,
      tabs: [...document.querySelectorAll(".edit-tabs li")].map((x) => x.textContent!.trim()),
      buttons: labels(),
    }).toEqual({
      edits: ["hold", "send", "hold"],
      tabs: ["README.md"],
      buttons: ["Keep editing", "Keep on this device and close", "Hide", "Close without these edits"],
    });
  });

  test("closing the last pane asks the window's question alone, with no pane question before or after it", async () => {
    await boot(undefined, { last_shown: true });
    resetLayout([terminalTab({ id: "live-term", terminalSessionId: "live-shell" })]);
    await drain();
    await seatedGhostty();
    const closeTerminal = vi.spyOn(api, "closeTerminal");
    hostCommand("app.pane.kill");
    await drain();

    expect({ pane: document.querySelector(".modal"), buttons: labels() }).toEqual({
      pane: null,
      buttons: ["Hide", "Close and Quit", "Cancel"],
    });

    document.querySelector<HTMLButtonElement>('[role="alertdialog"] button.cancel')!.click();
    await drain();

    expect({
      pane: document.querySelector(".modal"),
      window: document.querySelector('[role="alertdialog"]'),
      tabs: document.querySelectorAll('[role="tab"]').length > 0,
      closes: host.sent("answer_window_close").map((a) => (a as { close: boolean }).close),
      terminalsClosed: closeTerminal.mock.calls.length,
    }).toEqual({ pane: null, window: null, tabs: true, closes: [false], terminalsClosed: 0 });
  });
});

describe("closing the last pane of a window that is not the last shown", () => {
  test("with a live terminal and nothing at risk, asks the title bar's question, with no pane question", async () => {
    await boot();
    resetLayout([terminalTab({ id: "live-term", terminalSessionId: "live-shell" })]);
    await drain();
    await seatedGhostty();
    const closeTerminal = vi.spyOn(api, "closeTerminal");
    hostCommand("app.pane.kill");
    await drain();

    expect({ pane: document.querySelector(".modal"), buttons: labels(), closes: host.sent("answer_window_close").length }).toEqual({
      pane: null,
      buttons: ["Hide", "Close", "Cancel"],
      closes: 0,
    });

    document.querySelector<HTMLButtonElement>('[role="alertdialog"] button.cancel')!.click();
    await drain();

    expect({
      closes: host.sent("answer_window_close").map((a) => (a as { close: boolean }).close),
      tabs: document.querySelectorAll('[role="tab"]').length > 0,
      terminalsClosed: closeTerminal.mock.calls.length,
    }).toEqual({ closes: [false], tabs: true, terminalsClosed: 0 });
  });
});

describe("a desktop terminal window without a native close decision", () => {
  test("an emptied window gives the entire close to its host", async () => {
    host = fakeHost({ label: "terminal-exec" });
    await mountApp();
    resetLayout([]);
    await drain();
    const discard = vi.fn(async () => {});
    await closeEmptiedWindow({ movedOut: null, discard });

    expect({ discards: discard.mock.calls, asks: host.sent("request_close_window"), buttons: labels() }).toEqual({
      discards: [], asks: [undefined], buttons: [],
    });
  });

  test.each([
    ["title bar", "occupied", "app.window.confirmClose"],
    ["title bar", "empty", "app.window.confirmClose"],
    ["title bar", "covered", "app.window.confirmClose"],
    ["Close window", "occupied", "app.window.close"],
    ["Close window", "empty", "app.window.close"],
    ["last pane", "occupied", "app.pane.kill"],
  ] as const)("%s with the window %s asks only the host and preserves the session on refusal", async (_entry, state, command) => {
    host = fakeHost({ label: "terminal-exec" });
    host.answer("request_close_window", () => { throw new Error("desktop busy"); });
    await mountApp();
    resetLayout(state === "empty" ? [] : [fileTab({ id: "t1", path: "README.md", content: "edited", saved: "hello" })]);
    await drain();
    if (state === "covered") ui.disconnectBlocking = true;
    const edits: string[] = [];
    const stop = registerPendingEditFlush("t1", { send: () => void edits.push("send"), hold: () => (edits.push("hold"), false) });
    const requests = recordRequests(() => json({}));
    hostCommand(command);
    await drain();
    stop();

    expect({
      edits,
      deletes: requests.filter((r) => r.path === "/api/session" && r.method === "DELETE"),
      invokes: host.commands().filter((c) => c.includes("window") && c.includes("close")),
      buttons: labels(),
      occupied: hasAnyTab(),
      status: document.querySelector(".close-status .status-text")?.textContent,
    }).toEqual({
      edits: [], deletes: [], invokes: ["request_close_window"], buttons: [], occupied: state !== "empty", status: "close kept: desktop busy",
    });
  });

  test.each(["vocabulary", "registration"])("a failed %s leaves the title bar and the emptied window unable to discard", async (failure) => {
    host = fakeHost({ label: "terminal-exec", commands: failure === "vocabulary" ? null : PREFLIGHT_COMMANDS });
    host.answer("close_preflight_register", () => { throw new Error("registration unavailable"); });
    await mountApp();
    resetLayout([]);
    await drain();
    const requests = recordRequests(() => json({}));
    hostCommand("app.window.confirmClose");
    await drain();
    const status = document.querySelector(".close-status .status-text")?.textContent;
    const discard = vi.fn(async () => {});
    await closeEmptiedWindow({ movedOut: null, discard });

    expect({
      status,
      deletes: requests.filter((r) => r.path === "/api/session" && r.method === "DELETE"),
      discards: discard.mock.calls,
      closes: host.sent("request_close_window"),
      buttons: labels(),
    }).toEqual({ status: UNCONFIRMED_SENTENCE, deletes: [], discards: [], closes: [], buttons: [] });
  });
});

describe("the app on a desktop the page could not read", () => {
  test("the title bar's close of an empty window discards nothing and says why", async () => {
    await boot(null);
    resetLayout([]);
    await drain();
    // The session's discard goes out as a request of its own, so the count
    // is of what the page sends from here on.
    const requests = recordRequests(() => json({}));
    hostCommand("app.window.confirmClose");
    await drain();

    expect({
      deletes: requests.filter((r) => r.path === "/api/session" && r.method === "DELETE").length,
      closes: host.commands().filter((c) => c === "request_close_window" || c === "answer_window_close"),
      status: document.querySelector(".close-status")?.textContent?.trim() ?? ui.status,
    }).toEqual({
      deletes: 0,
      closes: [],
      status: "the app has not confirmed this window yet, so it was not closed; try again in a moment",
    });
  });
});
