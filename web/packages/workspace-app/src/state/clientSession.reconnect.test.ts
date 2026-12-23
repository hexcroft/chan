// @vitest-environment jsdom
//
// The session-ended cover's Reconnect resumes this page's client session and
// reloads into it through `reloadWindow()`, whose departure hooks keep the
// page's edits for its next load and which asks a desktop or phone app
// first. A refused reload keeps the page, says why and lets the person try
// again.

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { json, recordRequests, stopRecordingRequests } from "../__tests__/fetch";
import { registerBeforeReloadHook } from "../api/reloadHooks";
import { clientSession, reconnectClient } from "./clientSession.svelte";
import { setNotifyHandler } from "./notify.svelte";

const desktop = vi.hoisted(() => ({
  /// What `reloadWindow()` answers in place of the real one; null runs the
  /// real one.
  reload: vi.fn<() => Promise<void> | null>(),
}));

vi.mock("../api/desktop", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/desktop")>();
  return { ...actual, reloadWindow: () => desktop.reload() ?? actual.reloadWindow() };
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
