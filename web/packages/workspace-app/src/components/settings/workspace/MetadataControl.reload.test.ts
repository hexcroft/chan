// @vitest-environment jsdom
//
// Settings > This workspace > metadata archive: an import reloads the window
// once it is done, through `reloadWindow()`, whose departure hooks keep open
// tabs' edits for the next load and which asks a desktop or phone app first.
// A refused reload leaves the import done and the control's status line
// saying the window did not reload.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import MetadataControl from "./MetadataControl.svelte";
import { api } from "../../../api/client";
import type { MetadataImportReport } from "../../../api/types";
import { registerBeforeReloadHook } from "../../../api/reloadHooks";

const desktop = vi.hoisted(() => ({
  /// What `reloadWindow()` answers in place of the real one; null runs the
  /// real one.
  reload: vi.fn<() => Promise<void> | null>(),
}));

vi.mock("../../../api/desktop", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../../api/desktop")>();
  return { ...actual, reloadWindow: () => desktop.reload() ?? actual.reloadWindow() };
});

let app: Record<string, unknown> | null = null;
let order: string[] = [];
let originalLocation: Location;
let unhook: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  order = [];
  desktop.reload.mockReset().mockReturnValue(null);
  unhook = registerBeforeReloadHook(() => order.push("departure hooks"));
  vi.spyOn(api, "metadataImport").mockResolvedValue({ files: 2, bytes: 2048, rescanned: true } as MetadataImportReport);
  originalLocation = window.location;
  // jsdom's `location.reload` is non-configurable, so swap the object.
  Object.defineProperty(window, "location", {
    value: { ...originalLocation, reload: vi.fn(() => order.push("reload")) },
    configurable: true,
    writable: true,
  });
  app = mount(MetadataControl, { target: document.body });
  flushSync();
});

afterEach(() => {
  if (app) unmount(app);
  app = null;
  document.body.replaceChildren();
  unhook();
  Object.defineProperty(window, "location", { value: originalLocation, configurable: true, writable: true });
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function status(): string | null {
  return document.querySelector(".metadata-status")?.textContent ?? null;
}

/// Choose an archive, press Import and let the import answer.
async function importArchive(): Promise<void> {
  const input = document.querySelector<HTMLInputElement>(".metadata-file-input")!;
  Object.defineProperty(input, "files", { value: [new File(["archive"], "metadata.tar.zst")], configurable: true });
  input.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
  const importButton = [...document.querySelectorAll<HTMLButtonElement>(".metadata-import-actions button")].find(
    (button) => button.textContent?.trim() === "Import",
  )!;
  importButton.click();
  await vi.waitFor(() => expect(status()).toMatch(/; reloading\.\.\.$/));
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
  const imported = status()!.replace(/; reloading\.\.\.$/, "");

  await vi.advanceTimersByTimeAsync(700);
  flushSync();

  expect(order).toEqual([]);
  expect(status()).toBe(`${imported}; the window did not reload: the app kept the page`);
  expect(imported).toMatch(/^Imported 2 files/);
});
