// @vitest-environment jsdom
//
// Spent records over a fake store: a write proves only by reading back what it wrote, a bound never goes down, every refusal, an unreadable record among them, says which it was and leaves the store as it was, and a listing of every record answers null when any record cannot be read.

import { afterEach, describe, expect, test, vi } from "vitest";
import { SPENT_PREFIX } from "../recoveryCodec";
import { proveSpent, readSpent, spentRecords, writeSpent } from "./spent";

const NOW = 1_766_300_000_000;

/// A Map-backed `Storage` whose reads and writes a test can break.
class FakeStorage implements Storage {
  readonly items = new Map<string, string>();
  readonly writes: Array<[string, string]> = [];
  failGet: unknown = null;
  failSet: unknown = null;
  /// What a write stores in place of its value, for a store that answers a write it did not keep.
  mangle: ((value: string) => string | null) | null = null;
  failKey: unknown = null;
  /// Keys `key()` lists that the store does not hold, as a key another window removed after the listing.
  phantoms: string[] = [];

  get length(): number {
    return this.items.size + this.phantoms.length;
  }
  clear(): void {
    this.items.clear();
  }
  key(index: number): string | null {
    if (this.failKey !== null) throw this.failKey;
    return [...this.items.keys(), ...this.phantoms][index] ?? null;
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

describe("writeSpent", () => {
  test("a fresh write is proved, and a bound only goes up, the stored record kept for a lower or equal one", () => {
    vi.spyOn(Date, "now").mockReturnValue(NOW);
    const store = new FakeStorage();

    const answers = [writeSpent("c1", 5, store), writeSpent("c1", 3, store), writeSpent("c1", 5, store)];
    const kept = { writes: store.writes.length, record: readSpent("c1", store) };
    const raised = writeSpent("c1", 9, store);

    expect({ answers, kept, raised, record: readSpent("c1", store) }).toEqual({
      answers: ["proved", "proved", "proved"],
      kept: { writes: 1, record: { state: "spent", record: { format: 2, id: "c1", upTo: 5, writtenAt: NOW } } },
      raised: "proved",
      record: { state: "spent", record: { format: 2, id: "c1", upTo: 9, writtenAt: NOW } },
    });
  });

  test("a stored record that cannot be read, or a read that fails, is unreadable and left as it is", () => {
    const store = new FakeStorage();
    store.items.set(`${SPENT_PREFIX}c1`, record("c9", 3));
    const mismatched = writeSpent("c1", 9, store);
    store.failGet = new DOMException("the read failed", "UnknownError");
    const failed = writeSpent("c2", 9, store);

    expect({ mismatched, failed, writes: store.writes, kept: store.items.get(`${SPENT_PREFIX}c1`) }).toEqual({
      mismatched: "unreadable", failed: "unreadable", writes: [], kept: record("c9", 3),
    });
  });

  test("a write the store refuses says why: quota, a closed store, or any other error", () => {
    const answers: Record<string, string> = {};
    for (const [what, error] of [
      ["quota", new DOMException("full", "QuotaExceededError")],
      ["closed", new DOMException("denied", "SecurityError")],
      ["other", new DOMException("broken", "UnknownError")],
    ] as const) {
      const store = new FakeStorage();
      store.items.set(`${SPENT_PREFIX}c1`, record("c1", 2));
      store.failSet = error;
      answers[what] = writeSpent("c1", 3, store);
      expect(store.items.get(`${SPENT_PREFIX}c1`)).toBe(record("c1", 2));
    }

    expect(answers).toEqual({ quota: "quota", closed: "unavailable", other: "error" });
  });

  test("a store that answers a write it did not keep is an error", () => {
    const store = new FakeStorage();
    store.mangle = () => record("c1", 1);

    expect(writeSpent("c1", 3, store)).toBe("error");
  });

  test("a store the page may not use is unavailable: a read closed to it, or local storage out of reach", () => {
    const store = new FakeStorage();
    store.failGet = new DOMException("denied", "SecurityError");
    const closed = writeSpent("c1", 3, store);
    vi.spyOn(globalThis, "localStorage", "get").mockImplementation(() => {
      throw new DOMException("denied", "SecurityError");
    });

    expect({ closed, unreachable: writeSpent("c1", 3), writes: store.writes }).toEqual({ closed: "unavailable", unreachable: "unavailable", writes: [] });
  });

  test("a bound that is not a count is an error with nothing written", () => {
    const store = new FakeStorage();

    expect({ answers: [-1, 1.5, Number.NaN].map((upTo) => writeSpent("c1", upTo, store)), writes: store.writes }).toEqual({
      answers: ["error", "error", "error"], writes: [],
    });
  });
});

describe("spentRecords", () => {
  test("lists every spent record sorted by key with its id, bound and write time, and leaves other keys out", () => {
    const store = new FakeStorage();
    store.items.set(`${SPENT_PREFIX}c2`, record("c2", 4, 20));
    store.items.set("chan:recovery:notes", "not a spent record");
    store.items.set(`${SPENT_PREFIX}c1`, record("c1", 7, 10));

    expect(spentRecords(store)).toEqual([
      { key: `${SPENT_PREFIX}c1`, id: "c1", upTo: 7, writtenAt: 10 },
      { key: `${SPENT_PREFIX}c2`, id: "c2", upTo: 4, writtenAt: 20 },
    ]);
  });

  test("an empty store lists nothing, and a key gone by the time it is read is left out", () => {
    const store = new FakeStorage();
    const empty = spentRecords(store);
    store.items.set(`${SPENT_PREFIX}c1`, record("c1", 7, 10));
    store.phantoms.push(`${SPENT_PREFIX}c0`);

    expect({ empty, listed: spentRecords(store) }).toEqual({ empty: [], listed: [{ key: `${SPENT_PREFIX}c1`, id: "c1", upTo: 7, writtenAt: 10 }] });
  });

  test("answers null when any record cannot be read, when a read or the listing fails, or when local storage is out of reach", () => {
    const unreadable = new FakeStorage();
    unreadable.items.set(`${SPENT_PREFIX}c1`, record("c1", 7));
    unreadable.items.set(`${SPENT_PREFIX}c2`, "{oops");
    const failedRead = new FakeStorage();
    failedRead.items.set(`${SPENT_PREFIX}c1`, record("c1", 7));
    failedRead.failGet = new DOMException("the read failed", "UnknownError");
    const failedList = new FakeStorage();
    failedList.items.set(`${SPENT_PREFIX}c1`, record("c1", 7));
    failedList.failKey = new DOMException("the listing failed", "UnknownError");
    const answers = [spentRecords(unreadable), spentRecords(failedRead), spentRecords(failedList)];
    vi.spyOn(globalThis, "localStorage", "get").mockImplementation(() => {
      throw new DOMException("denied", "SecurityError");
    });

    expect([...answers, spentRecords()]).toEqual([null, null, null, null]);
  });

  test("with no store named, lists local storage", () => {
    globalThis.localStorage.setItem(`${SPENT_PREFIX}c1`, record("c1", 3, 5));

    expect(spentRecords()).toEqual([{ key: `${SPENT_PREFIX}c1`, id: "c1", upTo: 3, writtenAt: 5 }]);
  });
});
