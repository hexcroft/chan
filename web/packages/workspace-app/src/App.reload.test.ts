// @vitest-environment jsdom
//
// Reloading the window goes through `reloadWindow()` from every surface: the
// chord (Cmd+R on macOS, Ctrl+Shift+R elsewhere, so a plain Ctrl+R stays with
// the shell's reverse search), the host's `app.window.reload` command, and the
// pane menu's Reload row, which shows the chord the user's OS resolves. A
// reload the app refuses is not lost: from the chord, from a chord the user
// assigned to the command and from the host's command, as from the menus,
// the status bar says why and keeps saying it, nothing reloads the page
// another way, and no failed promise is left with nobody to hear it. Run
// from its row in the command deck, the refusal is the deck's to report, as
// it reports any command that fails: a passing line naming the command. A
// reload restores the layout the app last saved, so the save must also follow
// a pane's visible side and theme, which live on the pane rather than a tab,
// and a document's slide preview: whether it is open, on which slide, and
// whether it is playing.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

// The app's answer to a reload. The page's reload hands on a promise of its
// own, as the real one does: a spy watches the promise it returns, so a
// refusal nobody handled would not show if that promise went out.
const reload = vi.hoisted(() => ({ answer: vi.fn(async (): Promise<void> => {}) }));

vi.mock("./api/desktop", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./api/desktop")>()),
  reloadWindow: () => reload.answer().then(() => {}),
}));

vi.mock("./state/store.svelte", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./state/store.svelte")>()),
  schedulePersistStateToHash: vi.fn(),
  scheduleSessionSave: vi.fn(),
}));

import { hostCommand, mountApp, press, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { fileTab, resetLayout } from "./__tests__/tabs";
import { assignOverride, hydrateOverrides } from "./state/keymapOverrides.svelte";
import { renderTable } from "./state/shortcuts";
import { launcherPanel, schedulePersistStateToHash, scheduleSessionSave, ui } from "./state/store.svelte";
import { flipHybrid, type FileTab, type LeafNode, type SlidePreviewTabState } from "./state/tabs.svelte";

stubAppEnvironment();

let pane: LeafNode;

beforeEach(async () => {
  await mountApp();
  pane = resetLayout([fileTab({ id: "a-file", path: "README.md", content: "hello", saved: "hello" })]);
  await settle();
  vi.clearAllMocks();
});

afterEach(async () => {
  launcherPanel.open = false;
  launcherPanel.query = "";
  hydrateOverrides(undefined);
  await unmountApp();
  ui.status = null;
  ui.statusKind = null;
  vi.restoreAllMocks();
});

describe("the reload chord", () => {
  test("is Ctrl+Shift+R off macOS, leaving plain Ctrl+R to the shell", async () => {
    press({ key: "r", code: "KeyR", ctrlKey: true });
    await settle();
    expect(reload.answer).not.toHaveBeenCalled();

    press({ key: "R", code: "KeyR", ctrlKey: true, shiftKey: true });
    await settle();
    expect(reload.answer).toHaveBeenCalledTimes(1);
  });

  test("is Cmd+R on macOS", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(
      "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/537.36",
    );
    press({ key: "r", code: "KeyR", metaKey: true });
    await settle();
    expect(reload.answer).toHaveBeenCalledTimes(1);
  });

  test("reads that way in the shortcut table", () => {
    expect(renderTable("web", "linux")).toMatch(
      /^Reload window +Ctrl\+Shift\+R +\(Ctrl\+Shift\+R on Linux \/ Windows\)$/m,
    );
    expect(renderTable("native", "mac")).toMatch(/^Reload window +Cmd\+R /m);
  });
});

describe("the other ways to reload", () => {
  test("the host's reload command", async () => {
    hostCommand("app.window.reload");
    await settle();
    expect(reload.answer).toHaveBeenCalledTimes(1);
  });

  test("the pane's right-click menu Reload row, labelled with the chord", async () => {
    document
      .querySelector<HTMLElement>('[role="tablist"]')!
      .dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 10, clientY: 10 }));
    await settle();
    const row = [...document.querySelectorAll<HTMLButtonElement>(".hamburger-menu button")].find(
      (button) => button.querySelector(".menu-row-label")?.textContent === "Reload window",
    );
    expect(row?.querySelector(".menu-row-chord")?.textContent).toBe("Ctrl+Shift+R");

    row!.click();
    await settle();
    expect(reload.answer).toHaveBeenCalledTimes(1);
  });
});

/// The test runner's process, which hears a failed promise nobody handled;
/// jsdom's window does not.
const runner = globalThis as unknown as {
  process: {
    on: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
    off: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
  };
};

/// Let the deck redraw and a run it started answer.
async function turns(n = 8): Promise<void> {
  for (let i = 0; i < n; i += 1) {
    await settle();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

describe("a reload the app refuses", () => {
  test.each([
    ["the reload chord", () => void press({ key: "R", code: "KeyR", ctrlKey: true, shiftKey: true })],
    ["the host's reload command", () => hostCommand("app.window.reload")],
    [
      "a chord assigned to Reload window",
      () => {
        assignOverride("app.window.reload", "Ctrl+Alt+J");
        press({ key: "j", code: "KeyJ", ctrlKey: true, altKey: true });
      },
    ],
  ])("from %s says why on the status bar until dismissed, and is not tried another way", async (_from, ask) => {
    const unhandled: unknown[] = [];
    const record = (reason: unknown): void => void unhandled.push(reason);
    runner.process.on("unhandledRejection", record);
    try {
      reload.answer.mockRejectedValueOnce(new Error("the app kept this window open"));
      ask();
      await settle();
      // Node reports an unhandled rejection once the microtasks have run.
      await new Promise((resolve) => setTimeout(resolve, 0));
    } finally {
      runner.process.off("unhandledRejection", record);
    }

    expect({
      status: ui.status,
      kind: ui.statusKind,
      reloads: reload.answer.mock.calls.length,
      unhandled: unhandled.map(String),
    }).toEqual({
      status: "reload failed: the app kept this window open",
      kind: "persistent",
      reloads: 1,
      unhandled: [],
    });
  });

  test("from the command deck's Reload window is the deck's to report, as for any command it runs", async () => {
    reload.answer.mockRejectedValueOnce(new Error("the app kept this window open"));
    hostCommand("app.launcher.toggle");
    await turns();
    const input = document.querySelector<HTMLInputElement>(".deck-input");
    expect(input, "the deck is open").not.toBeNull();
    input!.value = "reload window";
    input!.dispatchEvent(new InputEvent("input", { bubbles: true, data: input!.value }));
    // The list the deck shows for the query, once it has redrawn.
    await turns();
    const row = [...document.querySelectorAll<HTMLButtonElement>(".deck-result")].find(
      (candidate) => candidate.querySelector(".deck-result-title")?.textContent === "Reload window",
    );
    expect(row, "the deck lists Reload window").toBeDefined();
    row!.click();
    await turns();

    expect({ status: ui.status, kind: ui.statusKind, reloads: reload.answer.mock.calls.length }).toEqual({
      status: "Reload window: the app kept this window open",
      kind: "transient",
      reloads: 1,
    });
  });
});

describe("what a reload restores", () => {
  test("a bare side flip is saved", async () => {
    flipHybrid(pane.id);
    await settle();
    expect(schedulePersistStateToHash).toHaveBeenCalled();
    expect(scheduleSessionSave).toHaveBeenCalled();
  });

  test("a pane theme change is saved", async () => {
    pane.theme = "light";
    await settle();
    expect(schedulePersistStateToHash).toHaveBeenCalled();
    expect(scheduleSessionSave).toHaveBeenCalled();
  });

  test.each([
    ["opening", (preview: SlidePreviewTabState) => (preview.open = true)],
    ["turning to another slide", (preview: SlidePreviewTabState) => (preview.index = 2)],
    ["starting to play", (preview: SlidePreviewTabState) => (preview.mode = "play")],
  ])("a slide preview's %s is saved", async (_change, change) => {
    pane = resetLayout([
      fileTab({
        id: "deck",
        path: "deck.md",
        content: "hello",
        saved: "hello",
        slidePreview: { open: false, index: 0, mode: "preview" },
      }),
    ]);
    await settle();
    vi.clearAllMocks();

    change((pane.tabs[0] as FileTab).slidePreview!);
    await settle();

    expect(schedulePersistStateToHash).toHaveBeenCalled();
    expect(scheduleSessionSave).toHaveBeenCalled();
  });
});
