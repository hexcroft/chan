// @vitest-environment jsdom
//
// The save term a tab's recovery copy reads: a classic save of the tab is
// running, or a save error stands while the tab's text is not its saved text.

import { afterEach, describe, expect, test, vi } from "vitest";
import { flushSync } from "svelte";
// @ts-expect-error Svelte publishes no type for the effect its rune transform compiles to.
import { effect_root, user_effect } from "svelte/internal/client";
import { api } from "../api/client";
import { saveInFlightOrFailed, saveTab } from "./tabs.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";

/// A tab whose typed text is not yet written, as the layout holds it.
function editedTab() {
  resetLayout([
    fileTab({ id: "saving", path: "notes/a.md", mode: "source", content: "typed", saved: "base", savedMtimeNs: "100000000000" }),
  ]);
  return readTab("saving")!;
}

/// Hold the next write until the test answers it.
function holdWrite(): (taken: Awaited<ReturnType<typeof api.write>>) => void {
  let answer: (taken: Awaited<ReturnType<typeof api.write>>) => void = () => {};
  vi.spyOn(api, "write").mockImplementation(() => new Promise((resolve) => (answer = resolve)));
  return (taken) => answer(taken);
}

const WRITTEN = { mtime: 200, mtime_ns: "200000000000" };

afterEach(() => {
  vi.restoreAllMocks();
  resetLayout();
});

describe("a tab's save in flight or failed", () => {
  test("a classic save counts while it runs, and not once it has landed", async () => {
    const tab = editedTab();
    const answer = holdWrite();
    const saving = saveTab(tab);
    const running = saveInFlightOrFailed(tab);
    answer(WRITTEN);
    await saving;

    expect({ running, landed: saveInFlightOrFailed(tab), saved: tab.saved }).toEqual({ running: true, landed: false, saved: "typed" });
  });

  test("a save error counts while the text is not saved, and one left on a clean tab does not", () => {
    const tab = editedTab();
    tab.saveError = "the file could not be written (disk full)";
    const unsaved = saveInFlightOrFailed(tab);
    // The person takes the text back to what the file holds.
    tab.content = tab.saved;

    expect({ unsaved, clean: saveInFlightOrFailed(tab), error: tab.saveError }).toEqual({
      unsaved: true,
      clean: false,
      error: "the file could not be written (disk full)",
    });
  });

  test("an effect reading it runs again when a save starts and when it lands", async () => {
    const tab = editedTab();
    const answer = holdWrite();
    const runs: boolean[] = [];
    const stop = effect_root(() => {
      user_effect(() => {
        runs.push(saveInFlightOrFailed(tab));
      });
    });
    flushSync();
    const saving = saveTab(tab);
    flushSync();
    const started = runs.at(-1);
    answer(WRITTEN);
    await saving;
    flushSync();
    stop();

    expect({ first: runs[0], started, landed: runs.at(-1) }).toEqual({ first: false, started: true, landed: false });
  });
});
