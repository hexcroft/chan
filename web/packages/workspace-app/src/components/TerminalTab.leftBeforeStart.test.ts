// @vitest-environment jsdom
//
// A terminal's view starts its terminal a tick after it mounts. A tab that
// leaves the layout within that tick reads as gone until the list of
// terminals drops its view, and the start then does nothing: it leaves no
// failed promise behind for the page. A terminal moved to another window
// leaves that fast, since its close sends nothing to the server.
//
// The app is mounted over the in-memory demo transport, because the list
// that keeps a terminal's view mounted past its tab is the app's own.

import { afterEach, beforeEach, expect, test, vi } from "vitest";

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import { mountApp, settle, stubAppEnvironment, unmountApp } from "../__tests__/app";
import { fileTab, resetLayout, terminalTab } from "../__tests__/tabs";
import { closeTab, hasAnyTab, markTerminalMovingOut } from "../state/tabs.svelte";

stubAppEnvironment();

/// The runner's own process, typed here rather than package-wide: an
/// unhandled rejection in a jsdom test is Node's, not the window's.
const runner = globalThis as unknown as {
  process: {
    on: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
    off: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
  };
};

beforeEach(async () => {
  await mountApp();
  resetLayout([fileTab({ id: "a-file", path: "README.md", content: "hello", saved: "hello" })]);
  await settle();
});

afterEach(async () => {
  await unmountApp();
});

test("a terminal moved to another window as its view mounts leaves no failed start behind", async () => {
  // Each failed promise nobody handled while the move runs.
  const failed: unknown[] = [];
  const record = (reason: unknown): void => void failed.push(reason);
  runner.process.on("unhandledRejection", record);
  try {
    const pane = resetLayout([terminalTab({ id: "moving", terminalSessionId: "moving-shell" })]);
    markTerminalMovingOut("moving");
    await closeTab(pane.id, "moving", { force: true });
    for (let i = 0; i < 10; i += 1) await settle();
    // Node reports an unhandled rejection once the microtasks have run.
    await new Promise((resolve) => setTimeout(resolve, 0));
  } finally {
    runner.process.off("unhandledRejection", record);
  }

  expect({ failed: failed.map(String), open: hasAnyTab() }).toEqual({ failed: [], open: false });
});
