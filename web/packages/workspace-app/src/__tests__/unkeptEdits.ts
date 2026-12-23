// A page whose open tab holds an edit that no recovery copy can keep, for
// tests of a caller that reloads the window for the app's own reasons: the
// recovery registry installed over one edited tab, the app's own reload
// hooks and edit proof registered (`windowReload`), and the device's
// storage refusing every recovery copy as full.

import { flushSync } from "svelte";
import { vi } from "vitest";

import { installRecoveryCopies } from "../state/recoveryCopies.svelte";
import "../state/windowReload";
import { workspace } from "../state/workspace.svelte";
import { fileTab, resetLayout } from "./tabs";

/// What a caller is told when the reload would lose that edit.
export const UNKEPT_EDITS = "unsaved edits would be lost. Recovery copy not kept: this device's storage is full.";

/// Opens the edited tab and makes its copy unkeepable. Returns the cleanup:
/// the registry's teardown and an empty layout. The storage spy ends with
/// the test's `vi.restoreAllMocks()`.
export function openUnkeepableEdit(): () => void {
  const realSet = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (key.startsWith("chan:recovery:")) throw new DOMException("the store is full", "QuotaExceededError");
    realSet.call(this, key, value);
  });
  workspace.info = { root: "/w", label: "w" } as never;
  resetLayout([fileTab({ id: "t1", path: "notes/a.md", content: "edited\n", saved: "saved\n" })]);
  const stop = installRecoveryCopies();
  flushSync();
  return () => {
    stop();
    resetLayout([]);
    flushSync();
    workspace.info = null;
  };
}
