// Helpers for tests that run a pumped tab through a simulated page's real tab, registry, offers and sync modules (`openPage` with `sync`): the tab's load, the copy a closed page left, and what the page's document sockets carried.

import { ChangeSet } from "@codemirror/state";
import { vi } from "vitest";

import type { FileResponse } from "../api/types";
import { applyLocalTransaction, loadReplica, serializeForRecovery } from "../state/replica/replica";
import type { Mirror } from "../state/replica/mirror";
import type { ReplicaCopy } from "../state/replica/wire";
import type { FileTab } from "../state/tabs.svelte";
import type { FakeLockManager } from "./fakeLocks";
import { openPage, settle, type Page, type PageOptions } from "./recoveryHarness";
import { L1 } from "./replicaPump";

export const PATH = "notes/a.md";
export const DISK = "hello\n";
export const CAP = 2_097_152;
export const TAB = "t1";

/// The replica copy a page left under `id`: DISK at version 1 of L1 with `X` typed at its start, queued as `id`:1 and never confirmed.
export function queuedCopy(id: string): ReplicaCopy {
  const loaded = loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: DISK, authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
  }, id);
  return serializeForRecovery(applyLocalTransaction(loaded, ChangeSet.of({ from: 0, insert: "X" }, DISK.length)).replica);
}

/// A read of `content` at PATH, at version 1 of the server object L1.
export function fileAnswer(content: string): FileResponse {
  return {
    path: PATH, content, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true, max_editable_bytes: CAP,
  };
}

/// Reads `content` into the tab as a Reload does; every later load of the page reads the same.
export async function loadTab(p: Page, content = DISK, id = TAB): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockResolvedValue(fileAnswer(content));
  await p.tabs.reloadTabFromDisk(id);
  await settle(p);
}

/// A page of window `client` with replica sync on and one tab of PATH that has loaded `content`: its pump has dialed and waits for the server's hello.
export async function pumpedPage(manager: FakeLockManager, client: string, content = DISK, options: Pick<PageOptions, "session" | "reload"> = {}): Promise<Page> {
  const p = await openPage(manager, client, { ...options, sync: true });
  p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
  await settle(p);
  await loadTab(p, content);
  return p;
}

export function tabOf(p: Page): FileTab {
  const t = p.harness.readTab(TAB);
  if (!t) throw new Error(`no tab ${TAB}`);
  return t;
}

export function hubOf(p: Page): Mirror {
  const hub = p.tabDocs.hubFor(TAB);
  if (hub === undefined) throw new Error(`no hub for ${TAB}`);
  return hub;
}

/// The id the tab's lifetime writes and numbers under now.
export function copyIdOf(p: Page): string {
  return p.copies.copyFieldsOf(tabOf(p).tabLifetimeId).copyId!;
}

/// The tab's queued numbers by client, with `names` standing for ids a test cannot spell.
export function queueOf(p: Page, names: Record<string, string> = {}): string[] {
  return p.replica.queueOf(hubOf(p).replica()).map((u) => `${names[u.client] ?? u.client}:${u.seq}`);
}

/// Every push the page's document sockets carried, as its numbers by client.
export function pushesOf(p: Page, names: Record<string, string> = {}): string[][] {
  return p.sync!.docSockets.flatMap((s) => s.pushes()).map((push) => push.updates.map((u) => `${names[u.clientID] ?? u.clientID}:${u.seq}`));
}

/// How often the page asked its lock manager for `id`'s copy lock.
export function asksFor(p: Page, id: string): number {
  return p.locks.requests.filter((r) => r.name === `chan:copy:${id}`).length;
}

/// The person's edit of the tab's whole text.
export async function typeText(p: Page, text: string): Promise<void> {
  const result = p.tabs.setTabContentByPerson(tabOf(p), text);
  if (result !== "applied") throw new Error(`the edit was ${result}`);
  await settle(p);
}
