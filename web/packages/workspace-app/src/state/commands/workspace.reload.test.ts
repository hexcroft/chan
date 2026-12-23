// @vitest-environment jsdom
//
// The Import metadata archive command reloads the window once the import is
// done, through `reloadWindowKeepingEdits()`, whose departure hooks keep
// open tabs' edits for the next load and which asks a desktop or phone app
// first. A page that stays (a refused reload, an app that kept the page, an
// edit no recovery copy can keep) leaves the import done and the status
// line saying the window did not reload.

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { openUnkeepableEdit, UNKEPT_EDITS } from "../../__tests__/unkeptEdits";
import { api } from "../../api/client";
import type { ReloadOutcome } from "../../api/desktop";
import type { MetadataImportReport } from "../../api/types";
import { registerBeforeReloadHook } from "../../api/reloadHooks";
import { commandById } from "../commands";
import { confirmState, resolveConfirm } from "../confirm.svelte";
import { ui } from "../store.svelte";
import "./workspace";

const desktop = vi.hoisted(() => ({
  /// What `reloadWindowKeepingEdits()` answers in place of the real one;
  /// null runs the real one.
  reload: vi.fn<() => Promise<ReloadOutcome> | null>(),
}));

vi.mock("../../api/desktop", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../api/desktop")>();
  return { ...actual, reloadWindowKeepingEdits: () => desktop.reload() ?? actual.reloadWindowKeepingEdits() };
});

const archive = new File(["archive"], "metadata.tar.zst");
let order: string[] = [];
let originalLocation: Location;
let unhook: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  order = [];
  desktop.reload.mockReset().mockReturnValue(null);
  unhook = registerBeforeReloadHook(() => order.push("departure hooks"));
  // The picker the command opens answers with the archive.
  vi.spyOn(HTMLInputElement.prototype, "click").mockImplementation(function (this: HTMLInputElement) {
    Object.defineProperty(this, "files", { value: [archive], configurable: true });
    this.onchange?.(new Event("change"));
  });
  vi.spyOn(api, "metadataImport").mockResolvedValue({ files: 2, bytes: 2048, rescanned: true } as MetadataImportReport);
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
  Object.defineProperty(window, "location", { value: originalLocation, configurable: true, writable: true });
  if (confirmState.open) resolveConfirm(false);
  ui.status = null;
  vi.useRealTimers();
  vi.restoreAllMocks();
});

/// Run the command, confirm the replace, and let the import answer.
async function importArchive(): Promise<void> {
  commandById("app.metadata.import")!.run();
  await vi.waitFor(() => expect(confirmState.open).toBe(true));
  resolveConfirm(true);
  await vi.waitFor(() => expect(ui.status).toBe("Imported; reloading..."));
}

test("reloads through the departure hooks once the import is done", async () => {
  await importArchive();
  expect(order).toEqual([]);

  await vi.advanceTimersByTimeAsync(700);

  expect(order).toEqual(["departure hooks", "reload"]);
});

test("a refused reload leaves the import done and says the window did not reload", async () => {
  desktop.reload.mockImplementationOnce(() => Promise.reject(new Error("the app kept the page")));
  await importArchive();

  await vi.advanceTimersByTimeAsync(700);

  expect(order).toEqual([]);
  expect(ui.status).toBe("Imported; the window did not reload: the app kept the page");
});

test("an app that kept the page leaves the import done and says the window did not reload", async () => {
  desktop.reload.mockImplementationOnce(() => Promise.resolve("stayed"));
  await importArchive();

  await vi.advanceTimersByTimeAsync(700);

  expect({ order, status: ui.status }).toEqual({ order: [], status: "Imported; the window did not reload" });
});

test("a reload that would lose an edit no copy can keep stays and says why", async () => {
  const close = openUnkeepableEdit();
  try {
    await importArchive();

    await vi.advanceTimersByTimeAsync(700);

    expect({ order, status: ui.status }).toEqual({
      order: ["departure hooks"],
      status: `Imported; the window did not reload: ${UNKEPT_EDITS}`,
    });
  } finally {
    close();
  }
});
