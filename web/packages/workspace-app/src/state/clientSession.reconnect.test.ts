// @vitest-environment jsdom
//
// The session-ended cover's Reconnect resumes this page's client session and
// reloads into it through `reloadWindowKeepingEdits()`, whose departure
// hooks keep the page's edits for its next load and which asks a desktop or
// phone app first. A page that stays lets the person try again: a refused
// reload says why, as does one that would lose an edit no recovery copy can
// keep, and an app that kept the page has nothing more to say.

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { json, recordRequests, stopRecordingRequests } from "../__tests__/fetch";
import { openUnkeepableEdit, UNKEPT_EDITS } from "../__tests__/unkeptEdits";
import type { ReloadOutcome } from "../api/desktop";
import { registerBeforeReloadHook } from "../api/reloadHooks";
import { clientSession, reconnectClient } from "./clientSession.svelte";
import { setNotifyHandler } from "./notify.svelte";

const desktop = vi.hoisted(() => ({
  /// What `reloadWindowKeepingEdits()` answers in place of the real one;
  /// null runs the real one.
  reload: vi.fn<() => Promise<ReloadOutcome> | null>(),
}));

vi.mock("../api/desktop", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/desktop")>();
  return { ...actual, reloadWindowKeepingEdits: () => desktop.reload() ?? actual.reloadWindowKeepingEdits() };
});

let order: string[] = [];
let notices: string[] = [];
let originalLocation: Location;
let unhook: () => void = () => {};

beforeEach(() => {
  order = [];
  notices = [];
  desktop.reload.mockReset().mockReturnValue(null);
  recordRequests((request) => {
    order.push(`${request.method} ${request.path}`);
    return json({});
  });
  setNotifyHandler((msg) => notices.push(msg));
  unhook = registerBeforeReloadHook(() => order.push("departure hooks"));
  originalLocation = window.location;
  // jsdom's `location.reload` is non-configurable, so swap the object.
  Object.defineProperty(window, "location", {
    value: { ...originalLocation, reload: vi.fn(() => order.push("reload")) },
    configurable: true,
    writable: true,
  });
});

afterEach(() => {
  unhook();
  stopRecordingRequests();
  Object.defineProperty(window, "location", { value: originalLocation, configurable: true, writable: true });
  clientSession.busy = false;
  vi.restoreAllMocks();
});

test("resumes the session, then reloads through the departure hooks", async () => {
  await reconnectClient();

  expect(order).toEqual(["POST /api/session/resume", "departure hooks", "reload"]);
  expect(notices).toEqual([]);
});

test("a refused reload keeps the page, says why and lets the person try again", async () => {
  desktop.reload.mockImplementationOnce(() => Promise.reject(new Error("the app kept the page")));

  await reconnectClient();

  expect(order).toEqual(["POST /api/session/resume"]);
  expect(notices).toEqual(["session reconnect: the app kept the page"]);
  expect(clientSession.busy).toBe(false);
});

test("an app that kept the page lets the person try again, with nothing to say", async () => {
  desktop.reload.mockImplementationOnce(() => Promise.resolve("stayed"));

  await reconnectClient();

  expect({ order, notices, busy: clientSession.busy }).toEqual({ order: ["POST /api/session/resume"], notices: [], busy: false });
});

test("a reload that would lose an edit no copy can keep stays, says why and lets the person try again", async () => {
  const close = openUnkeepableEdit();
  try {
    await reconnectClient();

    // The departure also saves the session, which is not this test's to count.
    expect({ resumed: order[0], departed: order.includes("departure hooks"), reloaded: order.includes("reload"), notices, busy: clientSession.busy }).toEqual({
      resumed: "POST /api/session/resume",
      departed: true,
      reloaded: false,
      notices: [`session reconnect: ${UNKEPT_EDITS}`],
      busy: false,
    });
  } finally {
    close();
  }
});
