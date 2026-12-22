// @vitest-environment jsdom
//
// The copy a pumped load resumed from another page load's claimed key, through the tabs module, its load's sweep and the registry. The claimed key may hold the only stored copy of the text the tab resumed until a copy of the tab's own that names it is proved, so the end of the tab's lifetime leaves it stored, and with it the text, whether the lifetime ends by call or by a forced close; with storage working, the tab's own copy keeps the text instead.
//
// Each page is loaded through `openPage` with replica sync on, over the one jsdom localStorage and one FakeLockManager.

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, plantReplica, recoveryKeys, settle, watchStorage, type Page } from "../__tests__/recoveryHarness";
import { L1 } from "../__tests__/replicaPump";
import type { FileResponse } from "../api/types";
import { applyLocalTransaction, loadReplica, replicaText, restoreFromRecovery, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";

const PATH = "notes/a.md";
const DISK = "hello\n";
const CAP = 2_097_152;

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  closePages();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// The copy another page load left under `id`: the file's text with one edit of its own, numbered 1 and never confirmed.
function queued(id: string): ReplicaCopy {
  const r = loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: DISK, authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
  }, id);
  return serializeForRecovery(applyLocalTransaction(r, ChangeSet.of({ from: 0, insert: "X" }, DISK.length)).replica);
}

function answer(content: string): FileResponse {
  return { path: PATH, content, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true, max_editable_bytes: CAP };
}

/// Whether a stored recovery copy holds `text`, whole or as its text.
function textStored(text: string): boolean {
  return recoveryKeys().some((k) => {
    const v = JSON.parse(localStorage.getItem(k) ?? "null") as { kind?: string; text?: string; copy?: ReplicaCopy } | null;
    if (v === null) return false;
    if (v.kind === "replica" && v.copy) return replicaText(restoreFromRecovery(v.copy, "reader")) === text;
    return v.text === text;
  });
}

/// A page whose tab of PATH loads the file and resumes the copy of "x" in its load's sweep; with `refused`, storage refuses every recovery copy but the claimed one. Answers the page, the claimed key and the pane.
async function resumedTab(refused: boolean): Promise<{ b: Page; xKey: string; pane: string }> {
  const xKey = plantReplica({ path: PATH, id: "x", copy: queued("x"), lineage: [{ id: "x", upTo: 1 }] });
  const watch = watchStorage(manager);
  if (refused) watch.writeFault = (key) => (key.startsWith("chan:recovery:") && key !== xKey ? new DOMException("full", "QuotaExceededError") : undefined);
  const b = await openPage(manager, "b", { sync: true });
  const pane = b.harness.resetLayout([b.harness.fileTab({ id: "t1", path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
  await settle(b);
  vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
  await b.tabs.reloadTabFromDisk("t1");
  await settle(b);
  return { b, xKey, pane: pane.id };
}

describe("a tab that resumed a claimed copy", () => {
  test("whose own copy storage refuses keeps the claimed key, and the text, when its lifetime ends", async () => {
    const { b, xKey } = await resumedTab(true);
    const lifetime = b.harness.readTab("t1")!.tabLifetimeId;
    const resumed = { text: b.tabDocs.hubFor("t1")!.text(), stored: b.copies.copyStatus(lifetime).stored, kept: localStorage.getItem(xKey) !== null };
    b.harness.resetLayout([]);
    b.copies.endTabLifetime(lifetime);
    await settle(b);

    expect({ resumed, ended: { kept: localStorage.getItem(xKey) !== null, recovered: textStored("Xhello\n"), holder: manager.holder("chan:copy:x") } }).toEqual({
      resumed: { text: "Xhello\n", stored: false, kept: true },
      ended: { kept: true, recovered: true, holder: null },
    });
  });

  test("whose own copy storage refuses keeps the claimed key, and the text, through a forced close", async () => {
    const { b, xKey, pane } = await resumedTab(true);
    const resumed = { text: b.tabDocs.hubFor("t1")!.text(), kept: localStorage.getItem(xKey) !== null };
    await b.tabs.closeTab(pane, "t1", { force: true });
    await settle(b);

    expect({ resumed, ended: { open: b.harness.readTab("t1") !== undefined, kept: localStorage.getItem(xKey) !== null, recovered: textStored("Xhello\n") } }).toEqual({
      resumed: { text: "Xhello\n", kept: true },
      ended: { open: false, kept: true, recovered: true },
    });
  });

  test("with storage working lets the claimed key go for its own copy, which keeps the text when its lifetime ends", async () => {
    const { b, xKey } = await resumedTab(false);
    const lifetime = b.harness.readTab("t1")!.tabLifetimeId;
    const resumed = { text: b.tabDocs.hubFor("t1")!.text(), stored: b.copies.copyStatus(lifetime).stored, kept: localStorage.getItem(xKey) !== null };
    b.harness.resetLayout([]);
    b.copies.endTabLifetime(lifetime);
    await settle(b);

    expect({ resumed, recovered: textStored("Xhello\n") }).toEqual({
      resumed: { text: "Xhello\n", stored: true, kept: false },
      recovered: true,
    });
  });
});
