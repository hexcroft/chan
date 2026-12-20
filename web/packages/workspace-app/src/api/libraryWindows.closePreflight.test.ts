// @vitest-environment jsdom
//
// The command deck's Hide and Close of the window showing this page, on an
// app with the close preflight: nothing changes on the server before the app
// has asked the page. A phone goes through its own Close or Back to
// Computers, which ask the page; the desktop through the window's own close,
// or its red dot's question for Hide; while the app has not confirmed the
// page nothing happens but a status line. Another window's Hide and Close
// are as before.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fakeHost, microtasks, PREFLIGHT_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";
import { closeView, resetClosePreflightForTests, startClosePreflight } from "../state/closePreflight.svelte";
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

describe("another window", () => {
  test("is closed by the server's action as before", async () => {
    await page("mobile", PHONE_COMMANDS);
    const deck = bridge();
    await buryLibraryWindow(deck, record("w-other"), true);

    expect(deck.runAction.mock.calls).toEqual([[{ action: "close_window", window_id: "w-other" }]]);
  });
});
