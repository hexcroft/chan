// @vitest-environment jsdom
//
// The command deck's Hide and Close of the window showing this page, on an
// app with the close preflight: nothing changes on the server before the app
// has asked the page. A phone goes through its own Close or Back to
// Computers, which ask the page; the desktop through the window's own
// explicit close, or for Hide the window's own hide, as the close and hide
// commands start them: a hide with nothing at risk goes ahead with the
// desktop's decision and no prompt, one with edits at risk asks, and either
// question knows the window's tmux session and whether the window is empty;
// while the app has not confirmed the page nothing happens but a status
// line. Another window's Hide and Close are as before.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fakeHost, microtasks, OLDER_COMMANDS, PREFLIGHT_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";
import { fileTab, resetLayout, terminalTab } from "../__tests__/tabs";
import { closeConfirmState, shownCloseQuestion } from "../state/closeConfirm.svelte";
import { answerWindowQuestion, closeView, resetClosePreflightForTests, startClosePreflight } from "../state/closePreflight.svelte";
import { UNCONFIRMED_SENTENCE } from "../state/closePreflightQuestion";
import type { ScopedLibraryWindow } from "./libraryCommand";
import { buryLibraryWindow, type LibraryWindowBridge } from "./libraryWindows";
import { resetHostVocabularyForTests } from "./nativeVocabulary";

type W = Window & typeof globalThis & { __CHAN_KEY_BRIDGE_MODE__?: unknown };

const PHONE_COMMANDS = [...PREFLIGHT_COMMANDS, "mobile_back_to_computers", "request_close_window"];

let host: FakeHost | null = null;

beforeEach(() => {
  window.history.replaceState(null, "", "/?w=w-self");
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  resetClosePreflightForTests();
  resetLayout([]);
  host?.remove();
  host = null;
  delete (window as W).__CHAN_KEY_BRIDGE_MODE__;
  resetHostVocabularyForTests();
  vi.restoreAllMocks();
});

function bridge(): LibraryWindowBridge & { runAction: ReturnType<typeof vi.fn>; refresh: ReturnType<typeof vi.fn> } {
  return {
    runAction: vi.fn().mockResolvedValue(undefined),
    refresh: vi.fn().mockResolvedValue(undefined),
    currentWindowId: () => "w-self",
    checkPage: vi.fn(),
    readSnapshot: vi.fn(),
  } as never;
}

function record(window_id: string): ScopedLibraryWindow {
  return {
    window_id,
    kind: "terminal",
    title: "Terminal",
    ordinal: 1,
    label: "",
    workspace_path: null,
    connected: true,
    hidden: false,
    control: false,
    tmux: false,
    origin: "native",
    launch_path: `/api/library/command-capabilities/cap/windows/${window_id}/launch`,
  };
}

/// The page on a phone app (`mobile`) or a desktop library window, its
/// standing read once the controller started: registered with `commands`,
/// or indeterminate with `commands: null`.
async function page(kind: "mobile" | "desktop", commands: string[] | null): Promise<FakeHost> {
  if (kind === "mobile") (window as W).__CHAN_KEY_BRIDGE_MODE__ = "mobile";
  host = fakeHost({ label: kind === "mobile" ? "main" : "lib-0a1b2c3d::w-self", commands });
  startClosePreflight();
  await microtasks(40);
  return host;
}

describe("the window showing this page", () => {
  test.each([
    ["Close", true, "request_close_window", undefined],
    ["Hide", false, "mobile_back_to_computers", undefined],
  ] as const)("a phone's %s goes through the app's own asking leave and changes nothing on the server", async (_what, close, command, args) => {
    const h = await page("mobile", PHONE_COMMANDS);
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), close);

    expect({ actions: deck.runAction.mock.calls.length, sent: h.sent(command) }).toEqual({ actions: 0, sent: [args] });
  });

  test("a desktop's Close starts the window's own close and changes nothing on the server", async () => {
    await page("desktop", PREFLIGHT_COMMANDS);
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), true);

    expect({ actions: deck.runAction.mock.calls.length, phase: closeView.phase }).toEqual({ actions: 0, phase: "busy" });
  });

  test.each([
    [{ outcome: "stayed_on_page", reason: "launcher_unavailable" }, "launcher_unavailable"],
    [{ outcome: "stayed_on_page", reason: "" }, "The app kept this window open"],
    [{ outcome: "unknown" }, "unreadable answer"],
    [null, "unreadable answer"],
    [new Error("the app refused the switch"), "the app refused the switch"],
  ] as const)("a phone Hide that stays on this page reports %s without another action", async (answer, reason) => {
    const h = await page("mobile", PHONE_COMMANDS);
    h.answer("mobile_back_to_computers", () => {
      if (answer instanceof Error) throw answer;
      return answer;
    });
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), false);

    expect({
      status: closeView.status,
      asked: h.sent("mobile_back_to_computers"),
      actions: deck.runAction.mock.calls,
      refresh: deck.refresh.mock.calls,
    }).toEqual({ status: `hide kept: ${reason}`, asked: [undefined], actions: [], refresh: [] });
  });

  test("a phone without a return command explains why Hide kept the window", async () => {
    const h = await page("mobile", PREFLIGHT_COMMANDS);
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), false);
    expect({ status: closeView.status, asked: h.sent("mobile_back_to_computers"), actions: deck.runAction.mock.calls }).toEqual({
      status: "hide kept: Back to Computers is unavailable", asked: [], actions: [],
    });
  });

  test("while the app has not confirmed the page, Close does nothing but say so", async () => {
    const h = await page("mobile", null);
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), true);

    expect({ actions: deck.runAction.mock.calls.length, closes: h.sent("request_close_window").length, status: closeView.status }).toEqual({
      actions: 0,
      closes: 0,
      status: UNCONFIRMED_SENTENCE,
    });
  });
});

let nextDecision = 1;

/// A close decision of a desktop with the close preflight.
function decision(over: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: `dec-${nextDecision++}`,
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "hidden_live",
    ...over,
  };
}

/// Let the window's close drain, prepare and reach its question or its end.
async function closeSettled(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await microtasks(40);
    flushSync();
  }
}

const tmuxTab = () => terminalTab({ id: "tmux", terminalSessionId: "tmux-shell", tmuxPane: { connection: 3, pane: "%1" } });

function buttons(): string[] | undefined {
  return closeView.question?.buttons.map((b) => b.label);
}

describe("a desktop window's Hide and Close of the window showing this page", () => {
  test("Hide of a clean tmux window hides it with the desktop's decision and shows no prompt", async () => {
    const h = await page("desktop", PREFLIGHT_COMMANDS);
    resetLayout([tmuxTab()]);
    h.answer("prepare_window_close", () => decision());
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), false);
    await closeSettled();
    const hides = h.sent("hide_window_from_close_confirm") as Array<Record<string, unknown>>;

    expect({
      actions: deck.runAction.mock.calls.length,
      hides: hides.map((hide) => [typeof hide.decision, hide.expectedConsequence]),
      prompt: closeConfirmState.open,
      shown: shownCloseQuestion(),
    }).toEqual({ actions: 0, hides: [["string", "hidden_live"]], prompt: false, shown: null });
  });

  test("Hide of a tmux window with edits at risk asks, and its Detach hands the window's tmux session to the desktop", async () => {
    const h = await page("desktop", PREFLIGHT_COMMANDS);
    resetLayout([tmuxTab(), fileTab({ id: "t1", path: "notes/a.md", content: "unsaved", saved: "saved" })]);
    h.answer("prepare_window_close", () => decision());
    h.answer("request_tmux_detach", () => new Promise(() => {}));
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), false);
    await closeSettled();
    const offered = buttons();
    answerWindowQuestion("detach");
    await closeSettled();

    expect({
      actions: deck.runAction.mock.calls.length,
      hides: h.sent("hide_window_from_close_confirm").length,
      detachOffered: offered?.includes("Detach"),
      detached: h.sent("request_tmux_detach"),
    }).toEqual({ actions: 0, hides: 0, detachOffered: true, detached: [{ terminalSessionId: "tmux-shell" }] });
  });

  test("Close of a tmux window is the window's explicit close: its question offers Detach", async () => {
    const h = await page("desktop", PREFLIGHT_COMMANDS);
    resetLayout([tmuxTab()]);
    h.answer("prepare_window_close", () => decision({ last_shown: true }));
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), true);
    await closeSettled();

    expect({ actions: deck.runAction.mock.calls.length, buttons: buttons() }).toEqual({
      actions: 0,
      buttons: ["Cancel", "Hide", "Close and Quit", "Detach"],
    });
  });

  test("Close of an emptied window is the window's explicit close: only Close or Cancel", async () => {
    const h = await page("desktop", PREFLIGHT_COMMANDS);
    resetLayout([]);
    h.answer("prepare_window_close", () => decision({ last_shown: true }));
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), true);
    await closeSettled();

    expect({ actions: deck.runAction.mock.calls.length, buttons: buttons() }).toEqual({
      actions: 0,
      buttons: ["Cancel", "Close and Quit"],
    });
  });
});

describe("a desktop window without a native close decision", () => {
  test.each([
    ["Hide", false, 0, "This window cannot be hidden."],
    ["Close", true, 1, null],
  ] as const)("%s never runs a server action before the desktop asks this page", async (_what, close, count, status) => {
    host = fakeHost({ label: "terminal-exec" });
    startClosePreflight();
    await microtasks(40);
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), close);

    expect({ actions: deck.runAction.mock.calls, closes: host.sent("request_close_window").length, status: closeView.status }).toEqual({
      actions: [], closes: count, status,
    });
  });

  test.each([
    ["Hide", false, { action: "set_window_visibility", window_id: "w-self", hidden: true }],
    ["Close", true, { action: "close_window", window_id: "w-self" }],
  ] as const)("%s keeps the server's action", async (_what, close, action) => {
    host = fakeHost({ label: "terminal-mode", commands: OLDER_COMMANDS });
    startClosePreflight();
    await microtasks(40);
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-self"), close);

    expect({ actions: deck.runAction.mock.calls, phase: closeView.phase }).toEqual({ actions: [[action]], phase: "idle" });
  });
});

describe("another window", () => {
  test("is closed by the server's action as before", async () => {
    await page("mobile", PHONE_COMMANDS);
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-other"), true);

    expect(deck.runAction.mock.calls).toEqual([[{ action: "close_window", window_id: "w-other" }]]);
  });
});
