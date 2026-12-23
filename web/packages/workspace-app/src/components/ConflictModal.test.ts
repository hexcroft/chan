// @vitest-environment jsdom
//
// ConflictModal, mounted over an open conflictDialog: the path it names, the
// state action each button runs, and which clicks dismiss it.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/tabs.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/tabs.svelte")>();
  return {
    ...actual,
    reloadConflictedTab: vi.fn(async () => {}),
    overwriteConflictedTab: vi.fn(async () => {}),
  };
});

import ConflictModal from "./ConflictModal.svelte";
import {
  conflictDialog,
  dismissConflict,
  overwriteConflictedTab,
  reloadConflictedTab,
} from "../state/tabs.svelte";
import {
  clickBackdrop,
  dialogIn,
  dialogName,
  focusOrigin,
  mountDialog,
  press,
  recordDocumentKeys,
  settle,
  unmountDialogs,
} from "../__tests__/dialog";

function button(target: HTMLElement, label: string): HTMLButtonElement {
  const found = [...target.querySelectorAll("button")].find((b) => b.textContent === label);
  if (!found) throw new Error(`no button labelled ${label}`);
  return found;
}

async function open(target: HTMLElement): Promise<void> {
  conflictDialog.open = true;
  conflictDialog.tabId = "tab-1";
  conflictDialog.path = "notes/today.md";
  await settle();
  expect(dialogIn(target), "the conflict dialog is open").not.toBeNull();
}

beforeEach(() => {
  vi.mocked(reloadConflictedTab).mockClear();
  vi.mocked(overwriteConflictedTab).mockClear();
});

afterEach(() => {
  dismissConflict();
  unmountDialogs();
});

describe("ConflictModal", () => {
  test("renders nothing while no conflict is open", () => {
    const target = mountDialog(ConflictModal);
    expect(dialogIn(target)).toBeNull();
  });

  test("names the conflicted path", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    expect(dialogIn(target)!.querySelector("code")!.textContent).toBe("notes/today.md");
  });

  test("is a modal dialog named by its title", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    const dialog = dialogIn(target)!;
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    expect(dialogName(dialog)).toBe("The file changed before your save");
    expect(target.textContent).toContain("The server refused this save because the file changed. Reload replaces this tab with the file text the server returns. Overwrite retries this tab's text and replaces other people's changes if the file has not changed again. Decide later closes this dialog without changing either text.");
  });

  test("takes focus when it opens, away from the surface behind it", async () => {
    const target = mountDialog(ConflictModal);
    focusOrigin();
    await open(target);
    expect(dialogIn(target)!.contains(document.activeElement)).toBe(true);
  });

  test("Reload and Overwrite run their state actions and Cancel dismisses", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    button(target, "Reload file (discard this tab's edits)").click();
    expect(reloadConflictedTab).toHaveBeenCalledTimes(1);
    button(target, "Overwrite file (revert others' edits)").click();
    expect(overwriteConflictedTab).toHaveBeenCalledTimes(1);

    button(target, "Decide later").click();
    await settle();
    expect(conflictDialog.open).toBe(false);
    expect(dialogIn(target)).toBeNull();
  });

  test("Escape dismisses it and goes no further", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    const reached = recordDocumentKeys();
    press(document.activeElement!, "Escape");
    reached.stop();
    await settle();
    expect(conflictDialog.open).toBe(false);
    expect(reached.keys, "keys that reached the document").toEqual([]);
  });

  test("closing returns focus to where it was when the dialog opened", async () => {
    const target = mountDialog(ConflictModal);
    const origin = focusOrigin();
    await open(target);
    button(target, "Decide later").click();
    await settle();
    expect(document.activeElement).toBe(origin);
  });

  test("Tab and Shift+Tab wrap between its first and last buttons", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    const reload = button(target, "Reload file (discard this tab's edits)");
    reload.focus();
    press(reload, "Tab");
    expect(document.activeElement, "Tab past Reload").toBe(button(target, "Decide later"));
    press(document.activeElement!, "Tab", { shiftKey: true });
    expect(document.activeElement, "Shift+Tab before Cancel").toBe(reload);
  });

  test("a click on the backdrop dismisses and a click inside the panel does not", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);

    dialogIn(target)!.querySelector("code")!.click();
    await settle();
    expect(conflictDialog.open, "a click inside the panel leaves the dialog open").toBe(true);

    clickBackdrop(target);
    await settle();
    expect(conflictDialog.open).toBe(false);
    expect(dialogIn(target)).toBeNull();
  });
});


describe("document conflict wording", () => {
  test("a retained disk conflict names the shared live text and the disk file", async () => {
    const target = mountDialog(ConflictModal);
    conflictDialog.diskConflicted = true;
    await open(target);
    expect(dialogName(dialogIn(target)!)).toBe("Choose the live document or the disk file");
    expect(target.textContent).toContain("Use disk text replaces the shared live document, including other people's live edits, with the file on disk. Overwrite disk writes the server's live document over the external disk changes. Text in this tab that has not reached the server is not included in that write.");
    button(target, "Use disk text (replace everyone's live edits)").click();
    button(target, "Overwrite disk (revert external edits)").click();
    expect(reloadConflictedTab).toHaveBeenCalledOnce();
    expect(overwriteConflictedTab).toHaveBeenCalledOnce();
  });
});
