// @vitest-environment jsdom
//
// Closing the window on the phone apps, from every way the app's page asks
// for it: the host's close command, the command deck's Close window, a chord
// assigned to it, the title bar's close of an empty window and of a window
// under the reconnect cover, and the close prompt's Close. A phone app with
// the close preflight owns the close: the page asks it to close and neither
// discards its session nor sends its DELETE first, so a close the person
// cancels in the app's question, or one the app's command rejects, leaves
// the session where it was, saving as before. While the app has not
// confirmed the page the close is refused with the status line and the app
// is not asked. A phone app older than the preflight keeps its order: the
// session's DELETE first, then the app.
//
// A fake phone app answers each invoke; the real app runs over the
// in-memory demo transport until the close, then over a recorded one.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./terminal/backend", async (importOriginal) =>
  (await import("./__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import { hostCommand, mountApp, press, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { fakeHost, PREFLIGHT_COMMANDS, type FakeHost } from "./__tests__/closePreflightHost";
import { json, recordRequests, type RecordedRequest } from "./__tests__/fetch";
import { fileTab, resetLayout } from "./__tests__/tabs";
import { setClosePreflightStanding } from "./api/desktop";
import { resetHostVocabularyForTests } from "./api/nativeVocabulary";
import { closeConfirmState, resolveCloseConfirm, uiCloseConfirm } from "./state/closeConfirm.svelte";
import { closeView, resetClosePreflightForTests } from "./state/closePreflight.svelte";
import { UNCONFIRMED_SENTENCE } from "./state/closePreflightQuestion";
import { allCommands } from "./state/commands";
import { resolveConfirm } from "./state/confirm.svelte";
import { resetConnectionHealthForTests } from "./state/connectionHealth.svelte";
import { assignOverride, hydrateOverrides } from "./state/keymapOverrides.svelte";
import {
  __testResetHashWriteBudget,
  __testResetSessionDiscarded,
  __testResetSessionWrites,
  __testSetBootstrapHydrated,
  clearRemoteApplyEmptyWindow,
  scheduleSessionSave,
  ui,
} from "./state/store.svelte";
import { layout, registerPendingEditFlush } from "./state/tabs.svelte";
import { __resetWindowLifecycle } from "./state/windowLifecycle.svelte";

stubAppEnvironment();

const PHONE_COMMANDS = [...PREFLIGHT_COMMANDS, "mobile_back_to_computers", "request_close_window"];
/// A phone app older than the close preflight: its vocabulary reads, and
/// lacks the registration.
const OLDER_PHONE_COMMANDS = ["native_vocabulary", "mobile_back_to_computers", "request_close_window"];

let host: FakeHost;
let requests: RecordedRequest[];
let stored: unknown = null;
/// What the close did to the first tab's pending edits before the app
/// answered: a phone app that asks the page drains it itself.
let edits: string[] = [];
let stopEdits: (() => void) | null = null;

async function drain(): Promise<void> {
  for (let i = 0; i < 15; i += 1) await settle();
}

beforeEach(() => {
  __testResetHashWriteBudget();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  stored = null;
  resetHostVocabularyForTests();
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(async () => {
  stopEdits?.();
  stopEdits = null;
  vi.useRealTimers();
  hydrateOverrides(undefined);
  resolveCloseConfirm("cancel");
  resolveConfirm(false);
  ui.disconnectBlocking = false;
  __resetWindowLifecycle();
  resetConnectionHealthForTests();
  await unmountApp();
  resetClosePreflightForTests();
  // The page's standing with the app outlives the controller.
  setClosePreflightStanding("undeclared");
  host?.remove();
  resetHostVocabularyForTests();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  clearRemoteApplyEmptyWindow();
  vi.restoreAllMocks();
});

const callers = [
  "the host's close command",
  "the command deck's Close window",
  "a chord assigned to Close window",
  "the title bar's close of an empty window",
  "the title bar's close under the reconnect cover",
  "the close prompt's Close",
] as const;
type Caller = (typeof callers)[number];

/// The app mounted on a phone app (the single webview's `main` label) that
/// advertises `commands`, with one clean tab, its requests recorded from
/// here on.
async function mountOnPhone(commands: string[] | null, prepare: (h: FakeHost) => void = () => {}): Promise<void> {
  host = fakeHost({ label: "main", commands });
  host.answer("close_window_refusal", () => null);
  prepare(host);
  await mountApp();
  resetLayout([fileTab({ id: "first", path: "README.md", content: "hello", saved: "hello" })]);
  await drain();
  requests = recordRequests((request) => {
    if (request.path === "/api/session") {
      if (request.method === "DELETE") stored = null;
      if (request.method === "PUT") stored = request.body;
      if (request.method === "GET") return stored ? json(stored) : new Response(null, { status: 204 });
    }
    return json({});
  });
  edits = [];
  stopEdits = registerPendingEditFlush("first", {
    send: () => void edits.push("send"),
    hold: () => (edits.push("hold"), false),
  });
}

async function closeFrom(caller: Caller): Promise<void> {
  if (caller === "the title bar's close of an empty window") resetLayout([]);
  if (caller === "the title bar's close under the reconnect cover") ui.disconnectBlocking = true;
  switch (caller) {
    case "the host's close command":
      hostCommand("app.window.close");
      break;
    case "the command deck's Close window":
      allCommands().find((command) => command.id === "app.window.close")!.run();
      break;
    case "a chord assigned to Close window":
      assignOverride("app.window.close", "Ctrl+Alt+J");
      press({ key: "j", code: "KeyJ", ctrlKey: true, altKey: true });
      break;
    case "the title bar's close of an empty window":
    case "the title bar's close under the reconnect cover":
      hostCommand("app.window.confirmClose");
      break;
    case "the close prompt's Close":
      hostCommand("app.window.confirmClose");
      await drain();
      expect(closeConfirmState.open, "the title bar's close asks first").toBe(true);
      document.querySelector<HTMLButtonElement>(".actions button.close")!.click();
      break;
  }
  await drain();
}

function sessionDeletes(): number {
  return requests.filter((r) => r.path === "/api/session" && r.method === "DELETE").length;
}

let nextLayout = 1;

/// Whether the window still saves its session: a layout change is written
/// after the save's debounce. The layout is one no earlier test saved, since
/// a save of what was last sent is skipped.
async function stillSaves(): Promise<boolean> {
  const path = `after-${nextLayout++}.md`;
  ui.disconnectBlocking = false;
  resetLayout([fileTab({ id: "after", path })]);
  await drain();
  vi.useFakeTimers();
  __testSetBootstrapHydrated(true);
  layout.focusColor = "green";
  scheduleSessionSave();
  await vi.advanceTimersByTimeAsync(750);
  vi.useRealTimers();
  return JSON.stringify(stored ?? "").includes(path);
}

describe("on a phone app with the close preflight", () => {
  test.each([
    ["navigated", { outcome: "navigated" }, "hide", null],
    ["cancelled", { outcome: "stayed_on_page", reason: "user_cancelled" }, "cancel", null],
    ["refused", { outcome: "stayed_on_page", reason: "launcher_unavailable" }, "cancel", "hide kept: launcher_unavailable"],
    ["rejected", new Error("the app is busy"), "cancel", "hide kept: the app is busy"],
  ] as const)("the prompt's Hide asks the app before sending any edit and respects its answer (%s)", async (_what, outcome, choice, status) => {
    await mountOnPhone(PHONE_COMMANDS, (h) => h.answer("mobile_back_to_computers", () => {
      if (outcome instanceof Error) throw outcome;
      return outcome;
    }));
    const answer = uiCloseConfirm();
    await drain();
    document.querySelector<HTMLButtonElement>(".actions button.hide")!.click();
    await drain();

    expect({
      edits,
      asked: host.sent("mobile_back_to_computers"),
      fallback: host.commands().filter((c) => c === "request_close_window" || c === "hide_window_from_close_confirm"),
      deletes: sessionDeletes(),
      prompt: closeConfirmState.open,
      status: document.querySelector(".close-status .status-text")?.textContent ?? null,
    }).toEqual({ edits: [], asked: [undefined], fallback: [], deletes: 0, prompt: false, status });
    await expect(answer).resolves.toBe(choice);
    if (choice === "cancel") expect(await stillSaves()).toBe(true);
  });

  test("the title bar prompt's Hide refuses an unconfirmed phone without sending edits", async () => {
    await mountOnPhone(null);
    hostCommand("app.window.confirmClose");
    await drain();
    document.querySelector<HTMLButtonElement>(".actions button.hide")!.click();
    await drain();

    expect({ edits, asked: host.sent("mobile_back_to_computers"), prompt: closeConfirmState.open, status: closeView.status }).toEqual({
      edits: [], asked: [], prompt: false, status: UNCONFIRMED_SENTENCE,
    });
  });

  test.each(callers)("%s, cancelled in the app's question, deletes and discards nothing", async (caller) => {
    await mountOnPhone(PHONE_COMMANDS, (h) =>
      h.answer("request_close_window", () => ({ outcome: "stayed_on_page", reason: "user_cancelled" })),
    );
    await closeFrom(caller);
    const sentAhead = [...edits];

    expect({
      asked: host.sent("request_close_window").length,
      deletes: sessionDeletes(),
      sentAhead,
      prompt: closeConfirmState.open,
      status: closeView.status,
      saves: await stillSaves(),
    }).toEqual({ asked: 1, deletes: 0, sentAhead: [], prompt: false, status: null, saves: true });
  });

  test.each(callers)("%s, rejected by the app's command, deletes and discards nothing and says why", async (caller) => {
    await mountOnPhone(PHONE_COMMANDS, (h) =>
      h.answer("request_close_window", () => {
        throw new Error("the app could not close the window");
      }),
    );
    await closeFrom(caller);

    expect({
      asked: host.sent("request_close_window").length,
      deletes: sessionDeletes(),
      prompt: closeConfirmState.open,
      status: closeView.status,
      saves: await stillSaves(),
    }).toEqual({
      asked: 1,
      deletes: 0,
      prompt: false,
      status: "close kept: the app could not close the window",
      saves: true,
    });
  });

  test.each(callers)("%s, while the app's registration fails, is refused: the app is not asked and nothing is deleted", async (caller) => {
    await mountOnPhone(PHONE_COMMANDS, (h) =>
      h.answer("close_preflight_register", () => {
        throw new Error("the app refused the registration");
      }),
    );
    await closeFrom(caller);

    expect({
      asked: host.sent("request_close_window").length,
      deletes: sessionDeletes(),
      prompt: closeConfirmState.open,
      status: closeView.status,
      saves: await stillSaves(),
    }).toEqual({ asked: 0, deletes: 0, prompt: false, status: UNCONFIRMED_SENTENCE, saves: true });
  });
});

describe("on a phone app older than the close preflight", () => {
  test("the prompt's Hide shows a refusal inline and stays open for another choice", async () => {
    const refusal = "The app could not hide this window.";
    await mountOnPhone([...OLDER_PHONE_COMMANDS, "hide_window_from_close_confirm"], (h) =>
      h.answer("hide_window_from_close_confirm", () => { throw new Error(refusal); }),
    );
    const answer = uiCloseConfirm();
    await drain();
    document.querySelector<HTMLButtonElement>(".actions button.hide")!.click();
    await drain();

    expect({
      asked: host.sent("hide_window_from_close_confirm"),
      fallback: host.sent("mobile_back_to_computers"),
      deletes: sessionDeletes(),
      prompt: closeConfirmState.open,
      refusal: closeConfirmState.refusal,
      inline: document.querySelector('.overlay .refusal[role="alert"]')?.textContent,
      status: closeView.status,
    }).toEqual({ asked: [undefined], fallback: [], deletes: 0, prompt: true, refusal, inline: refusal, status: null });
    document.querySelector<HTMLButtonElement>(".actions button.cancel")!.click();
    await expect(answer).resolves.toBe("cancel");
  });

  test.each(callers)("%s deletes the session, then asks the app to close", async (caller) => {
    const order: string[] = [];
    await mountOnPhone(OLDER_PHONE_COMMANDS, (h) => h.answer("request_close_window", () => void order.push("app asked to close")));
    requests = recordRequests((request) => {
      if (request.path === "/api/session" && request.method === "DELETE") order.push("session DELETE");
      return json({});
    });
    await closeFrom(caller);

    expect(order).toEqual(["session DELETE", "app asked to close"]);
  });
});
