// @vitest-environment jsdom
//
// Settings > This workspace > metadata archive: an import reloads the window
// once it is done, through `reloadWindowKeepingEdits()`, whose departure
// hooks keep open tabs' edits for the next load and which asks a desktop or
// phone app first. A page that stays (a refused reload, an app that kept the
// page, an edit no recovery copy can keep) leaves the import done and the
// control's status line saying the window did not reload.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import MetadataControl from "./MetadataControl.svelte";
import { openUnkeepableEdit, UNKEPT_EDITS } from "../../../__tests__/unkeptEdits";
import { api } from "../../../api/client";
import { setClosePreflightStanding, type ReloadOutcome } from "../../../api/desktop";
import { resetHostVocabularyForTests } from "../../../api/nativeVocabulary";
import type { MetadataImportReport } from "../../../api/types";
import { registerBeforeReloadHook } from "../../../api/reloadHooks";

const desktop = vi.hoisted(() => ({
  /// What `reloadWindowKeepingEdits()` answers in place of the real one;
  /// null runs the real one.
  reload: vi.fn<() => Promise<ReloadOutcome> | null>(),
}));

vi.mock("../../../api/desktop", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../../api/desktop")>();
  return { ...actual, reloadWindowKeepingEdits: () => desktop.reload() ?? actual.reloadWindowKeepingEdits() };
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

test.each([
  ["the page is registered with, which runs the page's departure itself", "registered", []],
  ["the page is not registered with", "undeclared", ["departure hooks"]],
] as const)("a desktop app %s keeps the page: the import is done and the status says the window did not reload", async (_case, standing, departure) => {
  const commands: string[] = [];
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: {
      invoke: async (cmd: string): Promise<unknown> => {
        commands.push(cmd);
        if (cmd === "native_vocabulary") {
          return { version: "0.140.0", build: "t", commands: ["native_vocabulary", "reload_window", "close_preflight_register"] };
        }
        if (cmd === "reload_window") return { outcome: "stayed_on_page", reason: "shutting_down" };
        return undefined;
      },
      metadata: { currentWindow: { label: "lib-0a1b::w-1" }, currentWebview: { label: "lib-0a1b::w-1" } },
    },
    configurable: true,
  });
  setClosePreflightStanding(standing);
  try {
    await importArchive();
    const imported = status()!.replace(/; reloading\.\.\.$/, "");

    await vi.advanceTimersByTimeAsync(700);
    flushSync();

    expect({ asked: commands.filter((c) => c === "reload_window").length, order, status: status() }).toEqual({
      asked: 1,
      order: departure,
      status: `${imported}; the window did not reload`,
    });
  } finally {
    setClosePreflightStanding("undeclared");
    Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
    resetHostVocabularyForTests();
  }
});

test("a reload that would lose an edit no copy can keep stays and says why", async () => {
  const close = openUnkeepableEdit();
  try {
    await importArchive();
    const imported = status()!.replace(/; reloading\.\.\.$/, "");

    await vi.advanceTimersByTimeAsync(700);
    flushSync();

    expect({ order, status: status() }).toEqual({
      order: ["departure hooks"],
      status: `${imported}; the window did not reload: ${UNKEPT_EDITS}`,
    });
  } finally {
    close();
  }
});
