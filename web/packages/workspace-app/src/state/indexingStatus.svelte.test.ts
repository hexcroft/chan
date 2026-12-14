// @vitest-environment jsdom

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { api } from "../api/client";
import type { IndexingEvent, IndexingStateNode } from "../api/types";
import { IndexingCache } from "./indexingStatus.svelte";

const root: IndexingStateNode = {
  path: "", state: "pending", children_count: 1, indexable_files: 1, indexed_files: 0,
};
const doc = { ...root, path: "docs", children_count: 0 };
const meta = { type: "meta", mode: "replace", root: "", activity: "idle", file: null } as const;
const done = { type: "done", revision: "1" } as const;
const initial: IndexingEvent[] = [meta, { type: "nodes", nodes: [root, doc] }, done];

function reply(...events: IndexingEvent[]) {
  vi.mocked(api.indexingState).mockImplementationOnce(async ({ onEvent }) => {
    for (const event of events) onEvent(event);
  });
}

let cache: IndexingCache;

beforeEach(() => {
  vi.useFakeTimers();
  cache = new IndexingCache();
  vi.spyOn(api, "indexingState").mockImplementation(() => new Promise(() => {}));
});

afterEach(() => {
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

test("readers share a single stream and only the last departure aborts it", async () => {
  const first = cache.observe();
  const second = cache.observe();
  const [{ signal, onEvent }] = vi.mocked(api.indexingState).mock.calls[0];
  onEvent(meta);
  onEvent({ type: "nodes", nodes: [root] });
  expect(cache.tree?.rows.size).toBe(1);
  first();
  await vi.advanceTimersByTimeAsync(6000);
  expect(api.indexingState).toHaveBeenCalledTimes(1);
  expect(signal.aborted).toBe(false);
  second();
  expect(signal.aborted).toBe(true);
  expect(cache.loading).toBe(false);
  expect(cache.tree).toBeNull();
  await vi.advanceTimersByTimeAsync(6000);
  expect(api.indexingState).toHaveBeenCalledTimes(1);
  expect(() => onEvent(done)).toThrow();
});

test("a late failure after cancellation cannot overwrite the new reader's completed revision", async () => {
  let fail!: (error: Error) => void;
  vi.mocked(api.indexingState).mockImplementationOnce(() => new Promise<void>((_, reject) => { fail = reject; }));
  const first = cache.observe();
  first();
  reply(...initial);
  const second = cache.observe();
  await vi.advanceTimersByTimeAsync(0);
  fail(new Error("stale failure"));
  await vi.advanceTimersByTimeAsync(0);
  expect(cache.revision).toBe("1");
  expect(cache.error).toBeNull();
  second();
  expect(cache.tree?.rows.get("docs")).toEqual(doc);
});

test("a replacement appears incrementally on first load and waits for completion on refresh", async () => {
  let finish!: () => void;
  vi.mocked(api.indexingState).mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
  const stop = cache.observe();
  const [{ onEvent }] = vi.mocked(api.indexingState).mock.calls[0];
  onEvent(meta);
  onEvent({ type: "nodes", nodes: [root] });
  const firstDraw = cache.topology;
  expect(firstDraw).toBeGreaterThan(0);
  onEvent({ type: "nodes", nodes: [doc] });
  expect(cache.topology).toBe(firstDraw);
  await vi.advanceTimersByTimeAsync(100);
  onEvent({ type: "nodes", nodes: [{ ...doc, path: "notes" }] });
  expect(cache.topology).toBeGreaterThan(firstDraw);
  expect(cache.revision).toBeUndefined();
  onEvent(done);
  finish();
  await vi.advanceTimersByTimeAsync(0);
  const previous = cache.tree;
  expect(previous?.rows.size).toBe(3);
  vi.mocked(api.indexingState).mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
  await vi.advanceTimersByTimeAsync(3000);
  const [request] = vi.mocked(api.indexingState).mock.calls[1];
  expect(request.since).toBe("1");
  request.onEvent(meta);
  request.onEvent({ type: "nodes", nodes: [root, doc] });
  expect(cache.tree).toBe(previous);
  request.onEvent({ ...done, revision: "2" });
  finish();
  await vi.advanceTimersByTimeAsync(0);
  expect(cache.tree?.rows.size).toBe(2);
  expect(cache.tree?.rows.has("notes")).toBe(false);
  expect(cache.revision).toBe("2");
  stop();
});

test("a failed patch changes neither coverage nor revision and the next poll resumes from the previous snapshot", async () => {
  const patch = { ...meta, mode: "patch" } as const;
  const row = { ...doc, state: "indexed", indexed_files: 1 } as const;
  const change: IndexingEvent = { type: "nodes", nodes: [row] };
  reply(...initial);
  reply(patch, change, { type: "error", error: "scan failed" });
  reply(patch, change, { ...done, revision: "2" });
  const stop = cache.observe();
  await vi.advanceTimersByTimeAsync(0);
  const tree = cache.tree;
  const topology = cache.topology;
  await vi.advanceTimersByTimeAsync(3000);
  expect(cache.error).toBe("scan failed");
  expect(cache.revision).toBe("1");
  expect(cache.tree?.rows.get("docs")).toEqual(doc);
  expect(cache.coverage).toBe(0);
  await vi.advanceTimersByTimeAsync(3000);
  expect(vi.mocked(api.indexingState).mock.calls.map(([r]) => r.since)).toEqual([undefined, "1", "1"]);
  expect(cache.error).toBeNull();
  expect(cache.revision).toBe("2");
  expect(cache.tree).toBe(tree);
  expect(cache.topology).toBe(topology);
  expect(cache.tree?.rows.get("docs")).toEqual(row);
  expect(cache.coverage).toBe(1);
  stop();
});

test.each<[IndexingEvent[], string]>([
  [[meta, { type: "nodes", nodes: [root] }], "Incomplete directory stream"],
  [[{ type: "nodes", nodes: [doc] }], "Unexpected directory stream event"],
  [[...initial, done], "Extra data after directory stream"],
])("does not accept an incomplete or malformed response %j", async (events, message) => {
  reply(...events);
  const stop = cache.observe();
  await vi.advanceTimersByTimeAsync(0);
  expect(cache.error).toBe(message);
  expect(cache.revision).toBeUndefined();
  expect(cache.loading).toBe(false);
  stop();
});

test("live progress wins over a slower poll and a brief edit stays visible for one pulse", async () => {
  cache.progress("ignored.md");
  const stop = cache.observe();
  const [{ onEvent }] = vi.mocked(api.indexingState).mock.calls[0];
  cache.progress("docs/first.md");
  cache.progress("notes/last.md");
  cache.progress(null);
  await vi.advanceTimersByTimeAsync(20);
  expect(cache.file).toBe("notes/last.md");
  onEvent({ ...meta, activity: "embedding", file: "old.md" });
  expect(cache.activity).toBe("indexing");
  expect(cache.file).toBe("notes/last.md");
  await vi.advanceTimersByTimeAsync(429);
  expect(cache.file).toBe("notes/last.md");
  await vi.advanceTimersByTimeAsync(1);
  expect(cache.file).toBeNull();
  expect(cache.activity).toBe("idle");
  cache.progress("queued.md");
  stop();
  await vi.advanceTimersByTimeAsync(20);
  expect(cache.file).toBeNull();
  expect(cache.activity).toBe("idle");
});
