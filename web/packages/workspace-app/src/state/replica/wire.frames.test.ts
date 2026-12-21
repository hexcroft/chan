import { describe, expect, it } from "vitest";
import {
  isClosedFrame,
  isConflictFrame,
  isFlushFrame,
  isMovedFrame,
  isPushFailedFrame,
  isPushReplyFrame,
  isRemovedFrame,
  isSyncResponse,
} from "./wire";

const L1 = "1".repeat(32);

/// The values no record guard takes: not an object, or an array.
const NOT_RECORDS: unknown[] = [null, undefined, 0, "push-failed", true, [], [{ type: "moved" }]];

function without(frame: Record<string, unknown>, key: string): Record<string, unknown> {
  const out = { ...frame };
  delete out[key];
  return out;
}

describe("push-failed", () => {
  const whole = { type: "push-failed", version: 4, epoch: L1, message: "the disk is full" };

  it("takes a version, an optional epoch and a message string", () => {
    expect(isPushFailedFrame(whole)).toBe(true);
    expect(isPushFailedFrame({ type: "push-failed", version: 0, message: "" })).toBe(true);
    expect(isPushFailedFrame({ ...whole, version: Number.MAX_SAFE_INTEGER })).toBe(true);
  });

  it("refuses a missing or malformed field", () => {
    for (const bad of [
      without(whole, "message"), without(whole, "version"),
      { ...whole, message: 7 }, { ...whole, message: null },
      { ...whole, version: -1 }, { ...whole, version: 1.5 }, { ...whole, version: "4" },
      { ...whole, version: Number.MAX_SAFE_INTEGER + 1 },
      { ...whole, epoch: 1 }, { ...whole, epoch: null },
      { ...whole, type: "push-ok" },
      ...NOT_RECORDS,
    ]) {
      expect(isPushFailedFrame(bad), JSON.stringify(bad)).toBe(false);
    }
  });

  it("is not a pacing reply, and a pacing reply is not a failure", () => {
    expect(isPushReplyFrame(whole)).toBe(false);
    expect(isPushFailedFrame({ type: "push-stale", version: 4, epoch: L1, message: "x" })).toBe(false);
    expect(isPushReplyFrame({ type: "push-stale", version: 4, epoch: L1 })).toBe(true);
  });
});

describe("moved", () => {
  it("is any record typed moved, whatever else it names", () => {
    expect(isMovedFrame({ type: "moved" })).toBe(true);
    expect(isMovedFrame({ type: "moved", to: "b.md", reason: 3, extra: { nested: true } })).toBe(true);
    expect(isMovedFrame({ type: "removed" })).toBe(false);
    expect(isMovedFrame({ kind: "moved" })).toBe(false);
    for (const bad of NOT_RECORDS) expect(isMovedFrame(bad)).toBe(false);
  });
});

describe("flush", () => {
  it("takes dirty with an optional time, size and error", () => {
    for (const ok of [
      { type: "flush", dirty: false },
      { type: "flush", dirty: false, mtime_ns: "1765800000000000000", size: 12 },
      { type: "flush", dirty: false, mtime_ns: null, size: 0 },
      { type: "flush", dirty: true },
      { type: "flush", dirty: true, error: "write failed" },
    ]) {
      expect(isFlushFrame(ok), JSON.stringify(ok)).toBe(true);
    }
  });

  it("refuses a missing dirty or a field of another type", () => {
    for (const bad of [
      { type: "flush" },
      { type: "flush", dirty: "false" },
      { type: "flush", dirty: 0 },
      { type: "flush", dirty: false, mtime_ns: 17 },
      { type: "flush", dirty: false, size: -1 },
      { type: "flush", dirty: false, size: 1.5 },
      { type: "flush", dirty: false, size: "12" },
      { type: "flush", dirty: true, error: null },
      { type: "flush", dirty: true, error: 5 },
      { type: "conflict", dirty: false },
      ...NOT_RECORDS,
    ]) {
      expect(isFlushFrame(bad), JSON.stringify(bad)).toBe(false);
    }
  });
});

describe("conflict", () => {
  it("takes active with an optional disk time and side", () => {
    for (const ok of [
      { type: "conflict", active: false },
      { type: "conflict", active: true, disk_side: "opaque" },
      { type: "conflict", active: true, disk_mtime_ns: "1765800000000000001", disk_side: "opaque" },
      { type: "conflict", active: true, disk_mtime_ns: null, disk_side: "opaque" },
    ]) {
      expect(isConflictFrame(ok), JSON.stringify(ok)).toBe(true);
    }
  });

  it("refuses a missing active or a field of another type", () => {
    for (const bad of [
      { type: "conflict" },
      { type: "conflict", active: "true" },
      { type: "conflict", active: true, disk_mtime_ns: 1 },
      { type: "conflict", active: true, disk_side: null },
      { type: "conflict", active: true, disk_side: 2 },
      { type: "flush", active: true },
      ...NOT_RECORDS,
    ]) {
      expect(isConflictFrame(bad), JSON.stringify(bad)).toBe(false);
    }
  });
});

describe("removed and closed", () => {
  it("removed is a record typed removed", () => {
    expect(isRemovedFrame({ type: "removed" })).toBe(true);
    expect(isRemovedFrame({ type: "closed" })).toBe(false);
    for (const bad of NOT_RECORDS) expect(isRemovedFrame(bad)).toBe(false);
  });

  it("closed takes an optional reason string", () => {
    expect(isClosedFrame({ type: "closed" })).toBe(true);
    expect(isClosedFrame({ type: "closed", reason: "session ended" })).toBe(true);
    expect(isClosedFrame({ type: "closed", reason: 1 })).toBe(false);
    expect(isClosedFrame({ type: "closed", reason: null })).toBe(false);
    expect(isClosedFrame({ type: "removed" })).toBe(false);
    for (const bad of NOT_RECORDS) expect(isClosedFrame(bad)).toBe(false);
  });
});

describe("sync response", () => {
  it("is a record whose frames are an array, read one by one later", () => {
    expect(isSyncResponse({ frames: [] })).toBe(true);
    expect(isSyncResponse({ frames: [{ type: "hello", caps: ["durable-ack", "lineage"] }, "not a frame"] })).toBe(true);
    for (const bad of [{}, { frames: null }, { frames: { 0: {} } }, { frames: "[]" }, ...NOT_RECORDS]) {
      expect(isSyncResponse(bad), JSON.stringify(bad)).toBe(false);
    }
  });
});
