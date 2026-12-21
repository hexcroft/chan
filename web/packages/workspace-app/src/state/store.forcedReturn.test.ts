// @vitest-environment jsdom
//
// A phone's leaves from this window as the store starts them: the server's
// own discard or hide of the window returns the phone to Computers naming its
// reason, without asking the page; the phone's Close of an emptied window
// changes nothing on the server before the app has asked the page, and does
// nothing while the app has not confirmed the page.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fakeHost, microtasks, PREFLIGHT_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";
import { sessionWindowId } from "../api/client";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";
import { closeView, resetClosePreflightForTests, startClosePreflight } from "./closePreflight.svelte";
import { UNCONFIRMED_SENTENCE } from "./closePreflightQuestion";
import { __testResetSessionDiscarded, closeEmptiedWindow, onWatchEvent } from "./store.svelte";
import { __resetWindowLifecycle } from "./windowLifecycle.svelte";

type W = Window & typeof globalThis & { __CHAN_KEY_BRIDGE_MODE__?: unknown };

const PHONE_COMMANDS = [...PREFLIGHT_COMMANDS, "mobile_back_to_computers", "request_close_window"];

let host: FakeHost | null = null;

beforeEach(() => {
  window.history.replaceState(null, "", "/?w=w-phone");
  (window as W).__CHAN_KEY_BRIDGE_MODE__ = "mobile";
});

afterEach(() => {
  resetClosePreflightForTests();
  host?.remove();
  host = null;
  delete (window as W).__CHAN_KEY_BRIDGE_MODE__;
  resetHostVocabularyForTests();
  __resetWindowLifecycle();
  __testResetSessionDiscarded();
  vi.restoreAllMocks();
});

/// A phone app's page, its standing with the app read once the controller
/// started: registered (`commands` with the preflight), or indeterminate
/// (`commands: null`, a vocabulary read that fails).
async function phone(commands: string[] | null = PHONE_COMMANDS): Promise<FakeHost> {
  host = fakeHost({ label: "main", commands });
  vi.spyOn(console, "warn").mockImplementation(() => {});
  startClosePreflight();
  await microtasks(40);
  return host;
}

describe("the server's own leave of this window", () => {
  test.each(["window_discarded", "window_hidden"] as const)("a %s push returns the phone to Computers naming the reason and the window", async (command) => {
    const h = await phone();
    onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command });
    await microtasks();

    expect(h.sent("mobile_back_to_computers")).toEqual([{ reason: command, windowId: "w-phone" }]);
  });
});

describe("the phone's Close of an emptied window", () => {
  test("asks the app first and discards nothing itself; a stay keeps the page and tries nothing else", async () => {
    const h = await phone();
    h.answer("request_close_window", () => ({ outcome: "stayed_on_page", reason: "user_cancelled" }));
    const discard = vi.fn(async () => {});
    await closeEmptiedWindow({ movedOut: null, discard });

    expect({ discards: discard.mock.calls.length, asked: h.commands().filter((c) => c === "request_close_window" || c === "mobile_back_to_computers") }).toEqual({
      discards: 0,
      asked: ["request_close_window"],
    });
  });

  test("does nothing but say so while the app has not confirmed the page", async () => {
    const h = await phone(null);
    const discard = vi.fn(async () => {});
    await closeEmptiedWindow({ movedOut: null, discard });

    expect({ discards: discard.mock.calls.length, closes: h.sent("request_close_window").length, status: closeView.status }).toEqual({
      discards: 0,
      closes: 0,
      status: UNCONFIRMED_SENTENCE,
    });
  });
});
