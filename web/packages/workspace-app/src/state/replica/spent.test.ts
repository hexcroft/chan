// @vitest-environment jsdom
//
// Spent records over a fake store: a write proves only by reading back what
// it wrote, a bound never goes down, and every refusal, an unreadable record
// among them, answers false with the store left as it was.

import { afterEach, describe, expect, test, vi } from "vitest";
import { SPENT_PREFIX } from "../recoveryCodec";
import { proveSpent, readSpent } from "./spent";

const NOW = 1_766_300_000_000;

/// A Map-backed `Storage` whose reads and writes a test can break.
class FakeStorage implements Storage {
  readonly items = new Map<string, string>();
  readonly writes: Array<[string, string]> = [];
  failGet: unknown = null;
  failSet: unknown = null;
  /// What a write stores in place of its value, for a store that answers
  /// a write it did not keep.
  mangle: ((value: string) => string | null) | null = null;

  get length(): number {
    return this.items.size;
  }
  clear(): void {
    this.items.clear();
  }
  key(index: number): string | null {
    return [...this.items.keys()][index] ?? null;
  }
  getItem(key: string): string | null {
    if (this.failGet !== null) throw this.failGet;
    return this.items.get(key) ?? null;
  }
  setItem(key: string, value: string): void {
    if (this.failSet !== null) throw this.failSet;
    this.writes.push([key, value]);
    const kept = this.mangle === null ? value : this.mangle(value);
    if (kept !== null) this.items.set(key, kept);
  }
  removeItem(key: string): void {
    this.items.delete(key);
  }
}

function record(id: string, upTo: number, writtenAt = 1): string {
  return JSON.stringify({ format: 2, id, upTo, writtenAt });
}

afterEach(() => {
  vi.restoreAllMocks();
  globalThis.localStorage.clear();
});

describe("proveSpent", () => {
  test("a fresh write stores the record under the spent prefix and proves it", () => {
    vi.spyOn(Date, "now").mockReturnValue(NOW);
    const store = new FakeStorage();

    expect(proveSpent("c1", 7, store)).toBe(true);

    expect([...store.items]).toEqual([[`${SPENT_PREFIX}c1`, `{"format":2,"id":"c1","upTo":7,"writtenAt":${NOW}}`]]);
    expect(readSpent("c1", store)).toEqual({ state: "spent", record: { format: 2, id: "c1", upTo: 7, writtenAt: NOW } });
  });

  test("a bound only goes up: a lower proof keeps the stored record and a higher one raises it", () => {
    const store = new FakeStorage();
    expect(proveSpent("c1", 5, store)).toBe(true);
    const five = store.items.get(`${SPENT_PREFIX}c1`);

    expect(proveSpent("c1", 3, store)).toBe(true);
    expect(proveSpent("c1", 5, store)).toBe(true);
    expect(store.items.get(`${SPENT_PREFIX}c1`)).toBe(five);
    expect(store.writes).toHaveLength(1);

    expect(proveSpent("c1", 9, store)).toBe(true);
    expect(readSpent("c1", store)).toMatchObject({ state: "spent", record: { upTo: 9 } });
  });

  test("a higher record another page wrote proves a lower bound untouched", () => {
    const store = new FakeStorage();
    store.items.set(`${SPENT_PREFIX}c1`, record("c1", 12, 5));

    expect(proveSpent("c1", 4, store)).toBe(true);

    expect(store.writes).toEqual([]);
    expect(store.items.get(`${SPENT_PREFIX}c1`)).toBe(record("c1", 12, 5));
  });

  test("records of other ids neither prove nor block one another", () => {
    const store = new FakeStorage();
    store.items.set(`${SPENT_PREFIX}c2`, record("c2", 50));

    expect(proveSpent("c1", 4, store)).toBe(true);

    expect(readSpent("c1", store)).toMatchObject({ state: "spent", record: { id: "c1", upTo: 4 } });
    expect(readSpent("c2", store)).toMatchObject({ state: "spent", record: { id: "c2", upTo: 50 } });
  });

  test.each([
    ["text that is not JSON", "{oops"],
    ["a JSON array", "[2]"],
    ["another format", JSON.stringify({ format: 1, id: "c1", upTo: 3, writtenAt: 1 })],
    ["another id", record("c9", 3)],
    ["a bound as a string", JSON.stringify({ format: 2, id: "c1", upTo: "3", writtenAt: 1 })],
    ["a negative bound", record("c1", -1)],
    ["a fractional bound", record("c1", 2.5)],
    ["no write time", JSON.stringify({ format: 2, id: "c1", upTo: 3 })],
  ])("an unreadable existing record (%s) answers false and is left as it is", (_what, raw) => {
    const store = new FakeStorage();
    store.items.set(`${SPENT_PREFIX}c1`, raw);

    expect(proveSpent("c1", 9, store)).toBe(false);

    expect(store.writes).toEqual([]);
    expect(store.items.get(`${SPENT_PREFIX}c1`)).toBe(raw);
    expect(readSpent("c1", store)).toEqual({ state: "unreadable" });
  });

  test("a read that throws answers false with nothing written", () => {
    const store = new FakeStorage();
    store.failGet = new DOMException("denied", "SecurityError");

    expect(proveSpent("c1", 3, store)).toBe(false);
    expect(store.writes).toEqual([]);
    expect(readSpent("c1", store)).toEqual({ state: "unreadable" });
  });

  test("a write the store refuses, quota included, answers false", () => {
    const store = new FakeStorage();
    store.items.set(`${SPENT_PREFIX}c1`, record("c1", 2));
    store.failSet = new DOMException("full", "QuotaExceededError");

    expect(proveSpent("c1", 3, store)).toBe(false);
    expect(store.items.get(`${SPENT_PREFIX}c1`)).toBe(record("c1", 2));
  });

  test.each([
    ["dropped", () => null],
    ["kept with a lower bound", () => record("c1", 1)],
    ["kept with other bytes", (value: string) => ` ${value}`],
  ])("a write the store answers but %s does not prove", (_what, mangle) => {
    const store = new FakeStorage();
    store.mangle = mangle;

    expect(proveSpent("c1", 3, store)).toBe(false);
  });

  test("a bound that is not a count is refused before any write", () => {
    const store = new FakeStorage();
    for (const upTo of [-1, 1.5, Number.NaN, Number.MAX_SAFE_INTEGER + 1]) expect(proveSpent("c1", upTo, store)).toBe(false);
    expect(store.writes).toEqual([]);
  });

  test("with no store named, writes local storage", () => {
    vi.spyOn(Date, "now").mockReturnValue(NOW);

    expect(proveSpent("c1", 4)).toBe(true);

    expect(globalThis.localStorage.getItem(`${SPENT_PREFIX}c1`)).toBe(record("c1", 4, NOW));
    expect(readSpent("c1")).toMatchObject({ state: "spent", record: { upTo: 4 } });
  });

  test("where local storage cannot be reached, answers false", () => {
    vi.spyOn(globalThis, "localStorage", "get").mockImplementation(() => {
      throw new DOMException("denied", "SecurityError");
    });

    expect(proveSpent("c1", 4)).toBe(false);
    expect(readSpent("c1")).toEqual({ state: "unreadable" });
  });
});

describe("readSpent", () => {
  test("an id with no record reads absent", () => {
    expect(readSpent("c1", new FakeStorage())).toEqual({ state: "absent" });
  });
});
