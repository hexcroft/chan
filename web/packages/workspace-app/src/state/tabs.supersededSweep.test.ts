// @vitest-environment jsdom
//
// A pumped tab's load superseded while it sweeps the recovery copies at its path, over the real registry, offers and sweep of a page with Web Locks. A newer load that ends without installing leaves the tab with the hub the earlier load installed: nothing dials until the earlier load's sweep has ended. That sweep no longer stands once it is superseded, so it resumes nothing: the pump then dials over the loaded text, and every copy the sweep met is offered as a banner, with nothing lost.

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, plantReplica, plantText, settle, type Page } from "../__tests__/recoveryHarness";
import { L1 } from "../__tests__/replicaPump";
import type { FileResponse } from "../api/types";
import { applyLocalTransaction, loadReplica, serializeForRecovery } from "./replica/replica";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const DISK = "hello\n";
const CAP = 2_097_152;
const TIMERS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// A whole replica copy another page left of the file's text with "X" typed at its start, numbered 1 under `id` and not confirmed, its lock free.
function plantQueued(id: string): void {
  let r = loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: DISK, authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
  }, id);
  r = applyLocalTransaction(r, ChangeSet.of({ from: 0, insert: "X" }, DISK.length)).replica;
  plantReplica({ path: PATH, id, copy: serializeForRecovery(r), lineage: [{ id, upTo: 1 }] });
}

function answer(content: string): FileResponse {
  return { path: PATH, content, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true, max_editable_bytes: CAP };
}

function tab(p: Page): FileTab {
  const t = p.harness.readTab("t1");
  if (!t) throw new Error("no tab t1");
  return t;
}

/// The text and queue of the tab's hub.
function contents(p: Page) {
  const hub = p.tabDocs.hubFor("t1");
  return hub === undefined ? null : { text: hub.text(), queue: p.replica.queueOf(hub.replica()).map((u) => `${u.client}:${u.seq}`) };
}

function sockets(p: Page): number {
  return p.sync!.docSockets.length;
}

/// Holds back the page's callback of the grant of `id`'s copy lock until the returned call, so a sweep that asks for it waits there.
function grantLate(p: Page, id: string): () => void {
  let letGo!: () => void;
  p.faults.late = { names: (n) => n === `chan:copy:${id}`, until: new Promise<void>((resolve) => (letGo = resolve)) };
  return letGo;
}

describe("a load superseded while it sweeps, by a newer load that installs nothing", () => {
  test("dials nothing until its sweep ends; then its pump dials over the loaded text and the copies are offered as banners, not resumed, none lost", async () => {
    vi.useFakeTimers({ toFake: [...TIMERS] });
    plantQueued("x");
    plantText({ path: PATH, id: "y", keyGen: null, text: "other\n" });
    const b = await openPage(manager, "b", { sync: true });
    const letGo = grantLate(b, "y");
    b.harness.resetLayout([b.harness.fileTab({ id: "t1", path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
    await settle(b);
    const read = vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const first = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    const sweeping = { loading: tab(b).loading, sockets: sockets(b), holderX: manager.holder("chan:copy:x") };
    read.mockRejectedValue(new Error("connection reset"));
    await b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    const whileSweepWaits = { loading: tab(b).loading, sockets: sockets(b), hub: contents(b) };
    letGo();
    await first;
    await settle(b);
    const after = {
      loading: tab(b).loading,
      hub: contents(b),
      offered: b.offers.copyOffers(tab(b).tabLifetimeId).map((o) => o.text).sort(),
      sockets: sockets(b),
      attachedAs: b.sync!.docSockets.at(-1)?.param("client") === b.tabDocs.hubFor("t1")?.replica().clientId,
    };

    expect({ sweeping, whileSweepWaits, after }).toEqual({
      sweeping: { loading: true, sockets: 0, holderX: "b" },
      whileSweepWaits: { loading: false, sockets: 0, hub: { text: DISK, queue: [] } },
      after: { loading: false, hub: { text: DISK, queue: [] }, offered: ["Xhello\n", "other\n"], sockets: 1, attachedAs: true },
    });
  });
});
