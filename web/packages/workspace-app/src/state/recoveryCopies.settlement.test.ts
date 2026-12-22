// @vitest-environment jsdom
//
// The copy of a pumped tab at a reset's settlement: stored in the turn the reset settles, before anything is published from where it left the replica, never by the debounce that follows ordinary edits. A crash right after the reset then finds a copy of what the reset decided, not the queue it judged.
//
// The page is loaded through `openPage` with replica sync on: the real tab, registry and pump over one FakeLockManager, with fake timers so no debounce runs unasked.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, hubOf, pumpedPage, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, recoveryKeys, settle, stored, type Page } from "../__tests__/recoveryHarness";
import { hello, snapshot } from "../__tests__/replicaPump";

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface StoredReplica {
  baseVersion: number | null;
  question: boolean;
  queue: number[];
}

/// The whole replica storage holds under the tab's allocator now, or null.
function storedReplica(p: Page): StoredReplica | null {
  const id = copyIdOf(p);
  const key = recoveryKeys().find((k) => k.endsWith(`:${id}`));
  const value = key === undefined ? null : stored(key);
  if (value?.kind !== "replica") return null;
  const copy = value.copy as { base: { version: number } | null; question: unknown; queue: Array<{ seq: number }> };
  return { baseVersion: copy.base?.version ?? null, question: copy.question !== null, queue: copy.queue.map((u) => u.seq) };
}

/// A pumped tab in window "a" with one edit queued before its first attach is answered, and that queue stored.
async function queuedAndStored(): Promise<Page> {
  const p = await pumpedPage(manager, "a");
  await typeText(p, `${DISK}one\n`);
  p.copies.storeCopyNow(tabOf(p).tabLifetimeId);
  await settle(p);
  return p;
}

describe("a reset's settlement", () => {
  test("that asks is stored with its question in the same turn, before any timer runs", async () => {
    const p = await queuedAndStored();
    const before = storedReplica(p);
    p.sync!.lastDocSocket().deliver(hello(), snapshot("other\n", 2, "gap", "unknown"));

    expect({ before, asked: hubOf(p).replica().question !== null, after: storedReplica(p) }).toEqual({
      before: { baseVersion: 1, question: false, queue: [1] },
      asked: true,
      after: { baseVersion: null, question: true, queue: [] },
    });
  });

  test("that keeps the queue on a new position is stored there before the push it leads to leaves", async () => {
    const p = await queuedAndStored();
    const before = storedReplica(p);
    const socket = p.sync!.lastDocSocket();
    const atPush: Array<StoredReplica | null> = [];
    const send = socket.send.bind(socket);
    socket.send = (frame) => {
      if ((JSON.parse(frame) as { type?: string }).type === "push") atPush.push(storedReplica(p));
      send(frame);
    };
    socket.deliver(hello(), snapshot(DISK, 5, "gap", 0));
    await settle(p);

    expect({ before, pushed: socket.pushes().map((push) => [push.version, push.updates.map((u) => u.seq)]), atPush }).toEqual({
      before: { baseVersion: 1, question: false, queue: [1] },
      pushed: [[5, [1]]],
      atPush: [{ baseVersion: 5, question: false, queue: [1] }],
    });
  });
});
