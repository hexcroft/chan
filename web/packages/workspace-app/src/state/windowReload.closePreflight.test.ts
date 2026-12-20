// @vitest-environment jsdom
//
// A reload on a page registered with the host's close preflight: the page
// invokes `reload_window` and nothing before it (no editor flush, no phone
// recovery, no departure step), never reloads itself after the host kept
// it or failed, and runs the reload's departure steps only inside the
// host's freeze for that reload. The departure steps themselves write the
// layout and the session and send no edit.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fakeHost, microtasks, PREFLIGHT_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";
import { json, recordRequests, stopRecordingRequests } from "../__tests__/fetch";
import { fileTab, resetLayout } from "../__tests__/tabs";
import { sessionWindowId } from "../api/client";
import { closePreflightStanding, reloadWindow, setClosePreflightStanding } from "../api/desktop";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";
import { resetClosePreflightForTests, startClosePreflight } from "./closePreflight.svelte";
import {
  __testResetSessionDiscarded,
  __testResetSessionWrites,
  __testSetBootstrapHydrated,
  __testSetSessionLoad,
  onWatchEvent,
  recoverFailedWindowClose,
} from "./store.svelte";
import { registerPendingEditFlush } from "./tabs.svelte";
import { __resetWindowLifecycle } from "./windowLifecycle.svelte";
import { runReloadDepartureSteps } from "./windowReload";

let host: FakeHost;
let originalLocation: Location;
let locationReload: ReturnType<typeof vi.fn>;

const ownReloadKey = () => `chan.layout.ownReload:${sessionWindowId()}`;

beforeEach(() => {
  vi.useFakeTimers();
  originalLocation = window.location;
  locationReload = vi.fn();
  Object.defineProperty(window, "location", {
    configurable: true,
    value: {
      href: "http://localhost:3000/?w=reload-registered",
      origin: "http://localhost:3000",
      pathname: "/",
      search: "?w=reload-registered",
      hash: "",
      reload: locationReload,
    },
  });
  window.history.replaceState({}, "", "/?w=reload-registered");
  sessionStorage.clear();
  localStorage.clear();
  resetHostVocabularyForTests();
  setClosePreflightStanding("undeclared");
  __resetWindowLifecycle();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  __testSetBootstrapHydrated(true);
  __testSetSessionLoad(true);
  resetLayout([fileTab({ id: "t1", path: "notes/a.md", content: "hello, edited", saved: "hello" })]);
  recordRequests((request) => (request.path === "/api/session" ? new Response(null, { status: 204 }) : json({})));
});

afterEach(() => {
  resetClosePreflightForTests();
  setClosePreflightStanding("undeclared");
  stopRecordingRequests();
  __testResetSessionWrites();
  __testResetSessionDiscarded();
  __resetWindowLifecycle();
  host?.remove();
  Object.defineProperty(window, "location", { configurable: true, value: originalLocation });
  resetHostVocabularyForTests();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

/// A registered page on a phone-capable desktop vocabulary, with an editor
/// whose flush records every hold and send.
async function registered(): Promise<{ edits: string[] }> {
  host = fakeHost({ commands: [...PREFLIGHT_COMMANDS, "mobile_recover_connection"] });
  startClosePreflight();
  await microtasks(40);
  expect(closePreflightStanding()).toBe("registered");
  const edits: string[] = [];
  registerPendingEditFlush("t1", { send: () => edits.push("send"), hold: () => (edits.push("hold"), false) });
  return { edits };
}

describe("reload on a registered page", () => {
  test("invokes only reload_window: no editor flush, no phone recovery, no departure step before it", async () => {
    const { edits } = await registered();
    host.answer("reload_window", () => ({ outcome: "navigated" }));
    const before = host.commands().length;
    await reloadWindow();

    expect({
      commands: host.commands().slice(before),
      edits,
      ownReload: sessionStorage.getItem(ownReloadKey()),
      browserReload: locationReload.mock.calls.length,
    }).toEqual({ commands: ["reload_window"], edits: [], ownReload: null, browserReload: 0 });
  });

  test("a stay keeps the page and is never followed by a browser reload", async () => {
    await registered();
    host.answer("reload_window", () => ({ outcome: "stayed_on_page", reason: "user_cancelled" }));
    await reloadWindow();

    expect(locationReload).not.toHaveBeenCalled();
  });

  test("a failed reload_window rejects and is never followed by a browser reload", async () => {
    await registered();
    host.answer("reload_window", () => {
      throw new Error("reload refused");
    });

    await expect(reloadWindow()).rejects.toThrow("reload refused");
    expect(locationReload).not.toHaveBeenCalled();
  });
});

describe("the reload's departure steps", () => {
  test("write the layout and the session and send no edit", () => {
    const edits: string[] = [];
    const stop = registerPendingEditFlush("t1", { send: () => edits.push("send"), hold: () => (edits.push("hold"), false) });
    const hash = vi.spyOn(window.history, "replaceState");
    runReloadDepartureSteps();
    stop();

    expect({ edits, hash: hash.mock.calls.length > 0, ownReload: sessionStorage.getItem(ownReloadKey()) }).toEqual({
      edits: [],
      hash: true,
      ownReload: "1",
    });
  });

  test("a throwing layout write does not skip the session save", () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    vi.spyOn(window.history, "replaceState").mockImplementation(() => {
      throw new Error("history refused");
    });
    runReloadDepartureSteps();

    expect(sessionStorage.getItem(ownReloadKey())).toBe("1");
  });

  test("write nothing for a window the library discarded", () => {
    runReloadDepartureSteps();
    const markedWhileLive = sessionStorage.getItem(ownReloadKey());
    sessionStorage.clear();
    onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "window_discarded" });
    recoverFailedWindowClose("navigation failed");
    vi.advanceTimersByTime(15_000);
    const hash = vi.spyOn(window.history, "replaceState");
    const writes = vi.spyOn(Storage.prototype, "setItem");
    runReloadDepartureSteps();

    expect({ markedWhileLive, hash: hash.mock.calls.length, writes: writes.mock.calls.length }).toEqual({
      markedWhileLive: "1",
      hash: 0,
      writes: 0,
    });
  });
});
