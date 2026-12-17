// Format-1 recovery entries across windows of one origin, as this release
// reads them. An earlier release's page wrote one entry per file and held the
// lock `chan:editor-load:<its load id>` for its life, stamping its entries
// `liveness: "lock"` once it held it; this release writes no such entry and
// holds no such lock, so the writers here are older windows modelled by hand:
// a client of the shared fake lock manager that holds the load lock, and the
// entries they leave in the one shared localStorage. `kill` ends a window the
// way a closed or crashed page ends. No test here reads a clock or waits for
// time to pass: a writer is gone only when its lock is released.
//
// Each reading window is its own instance of the editorBuffer module, which
// takes its page's `window` and lock manager when it loads, for its
// `storage` listener and its liveness reads. Each loads with a stand-in
// window that forwards every other property to the real one and keeps
// listeners of its own, so an event reaches one window and not another. A
// browser fires `storage` in every other document of the origin and never in
// the one that wrote, so `deliver` dispatches it to every reading window but
// the writer.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager, settleLocks, type FakeLockClient } from "../__tests__/fakeLocks";
import { loadLockName } from "./editorLiveness";
import { LEGACY_CONSUMED_KEY } from "./recoveryCodec";

type BufferModule = typeof import("./editorBuffer");
type Offer = import("./editorBuffer").RecoveryOffer | null;

const PATH = "notes/plan.md";
const SAVED = "# Plan\n";
const KEY = `chan:editor-buffer:${PATH}`;

let manager: FakeLockManager;
/// Each write's `updatedAt`, so every write is a version of its own.
let clock = 0;

/// A window of this release, reading entries.
interface Reader {
  id: string;
  mod: BufferModule;
  page: PageEvents;
}

/// A window of an earlier release, writing entries.
interface Writer {
  id: string;
  sessionId: string;
  lock: string;
  /// Stores `content` as the window's entry for `PATH`; stamped when the
  /// window holds its load lock, unless told otherwise.
  write(content: string, opts?: { stamp?: boolean; updatedAt?: number }): void;
  /// The entry's removal, as that release's Discard and clean-tab clear did.
  clear(): void;
  kill(): void;
}

/// A window's own listeners, counted by event type.
class PageEvents extends EventTarget {
  readonly counts = new Map<string, number>();
  override addEventListener(type: string, listener: EventListenerOrEventListenerObject | null, options?: AddEventListenerOptions | boolean): void {
    super.addEventListener(type, listener, options);
    this.counts.set(type, (this.counts.get(type) ?? 0) + 1);
  }
  override removeEventListener(type: string, listener: EventListenerOrEventListenerObject | null, options?: EventListenerOptions | boolean): void {
    super.removeEventListener(type, listener, options);
    this.counts.set(type, (this.counts.get(type) ?? 0) - 1);
  }
}

let readers: Reader[] = [];

/// The storage event for `key`, as the browser fires it after a write by
/// `by` (null: a window that is not a reader here) in every other reader.
function deliver(by: Reader | null = null, key: string | null = KEY): void {
  for (const reader of readers) {
    if (reader !== by) reader.page.dispatchEvent(new StorageEvent("storage", { key }));
  }
}

/// Opens a window of an earlier release: it holds its load lock for its life
/// (unless its page had no Web Locks) and writes its entries by hand.
async function olderWindow(id: string, opts: { locks?: boolean } = {}): Promise<Writer> {
  const locks = opts.locks ?? true;
  const sessionId = `${id}-load`;
  const lock = loadLockName(sessionId);
  if (locks) {
    void manager.client(id).request(lock, () => new Promise(() => {}));
    await settleLocks();
  }
  return {
    id,
    sessionId,
    lock,
    write(content, { stamp = locks, updatedAt = (clock += 1) } = {}) {
      localStorage.setItem(KEY, JSON.stringify({ content, updatedAt, path: PATH, sessionId, ...(stamp ? { liveness: "lock" } : {}) }));
    },
    clear() {
      localStorage.removeItem(KEY);
    },
    kill() {
      manager.kill(id);
    },
  };
}

/// Opens a window of this release: a fresh module instance whose page sees
/// `locks` as its lock manager (the shared fake's view for this window by
/// default, none when null).
async function openReader(id: string, locks: FakeLockClient | null | "default" = "default"): Promise<Reader> {
  vi.resetModules();
  const view = locks === "default" ? manager.client(id) : locks;
  Object.defineProperty(globalThis.navigator, "locks", { value: view ?? undefined, configurable: true });
  const page = new PageEvents();
  const real = globalThis.window;
  const standIn = new Proxy(real, {
    get(target, prop) {
      if (prop === "addEventListener" || prop === "removeEventListener" || prop === "dispatchEvent") {
        return (page[prop] as (...args: unknown[]) => unknown).bind(page);
      }
      return Reflect.get(target, prop, target);
    },
  });
  Object.defineProperty(globalThis, "window", { value: standIn, configurable: true, writable: true });
  let mod: BufferModule;
  try {
    mod = await import("./editorBuffer");
  } finally {
    Object.defineProperty(globalThis, "window", { value: real, configurable: true, writable: true });
  }
  await settleLocks();
  const reader = { id, mod, page };
  readers.push(reader);
  return reader;
}

/// Every decision a reader's tab is handed for `PATH`, newest last.
function watch(reader: Reader, saved = SAVED) {
  const seen: Offer[] = [];
  const stop = reader.mod.watchRecoveryOffer(PATH, PATH, saved, (offer) => void seen.push(offer));
  return {
    seen,
    stop,
    get last(): Offer | undefined {
      return seen.at(-1);
    },
  };
}

const stored = () => {
  const raw = localStorage.getItem(KEY);
  return raw === null ? null : (JSON.parse(raw) as Record<string, unknown>);
};

beforeEach(() => {
  manager = new FakeLockManager();
  readers = [];
  localStorage.clear();
});

afterEach(() => {
  delete (globalThis.navigator as { locks?: unknown }).locks;
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("a writer's liveness", () => {
  test("a live writer's text is not offered; when the writer goes, the offer appears without a new decision", async () => {
    const a = await olderWindow("a");
    a.write("unsaved in a");
    const b = await openReader("b");

    const tab = watch(b);
    await settleLocks();
    const whileAlive = { last: tab.last, waiting: manager.waiting(a.lock) };
    a.kill();
    await settleLocks();

    expect(whileAlive).toEqual({ last: null, waiting: 1 });
    expect(tab.last?.writer).toBe("gone");
    expect(tab.last?.buffer.content).toBe("unsaved in a");
    expect(manager.holder(a.lock), "the reader released the writer's name at once").toBeNull();
  });

  test("a writer gone before the reader looks is offered as gone", async () => {
    const a = await olderWindow("a");
    a.write("left by a");
    a.kill();
    const b = await openReader("b");

    const tab = watch(b);
    await settleLocks();
    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "left by a" });
  });

  test("lock handoff: every reader waiting on a writer decides once the writer goes, and none keeps its lock", async () => {
    const a = await olderWindow("a");
    a.write("unsaved in a");
    const b = await openReader("b");
    const c = await openReader("c");

    const inB = watch(b);
    const inC = watch(c);
    await settleLocks();
    const before = { b: inB.last, c: inC.last, waiting: manager.waiting(a.lock) };
    a.kill();
    await settleLocks();

    expect(before).toEqual({ b: null, c: null, waiting: 2 });
    expect([inB.last?.writer, inC.last?.writer]).toEqual(["gone", "gone"]);
    expect({ holder: manager.holder(a.lock), waiting: manager.waiting(a.lock) }).toEqual({ holder: null, waiting: 0 });
  });

  test("two older windows on one path: the last writer's text is offered to no one while both live, and once it goes though the other still lives", async () => {
    const a = await olderWindow("a");
    const b = await olderWindow("b");
    a.write("unsaved in a");
    b.write("unsaved in b");
    const r = await openReader("r");

    const tab = watch(r);
    await settleLocks();
    const bothLive = tab.last;
    b.kill();
    await settleLocks();

    expect(bothLive).toBeNull();
    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "unsaved in b" });
  });

  test.each(["after the reader reads storage", "between the reader's probe and its queued request"] as const)(
    "a writer that disappears %s is offered as gone",
    async (when) => {
      const a = await olderWindow("a");
      // B's lock manager kills A as the probe's snapshot comes back, so the
      // probe sees A alive and the request queued after it finds A gone.
      const plain = manager.client("b");
      const racing: FakeLockClient = {
        query: async () => {
          const snapshot = await plain.query();
          if (when === "between the reader's probe and its queued request") a.kill();
          return snapshot;
        },
        request: plain.request,
      };
      const b = await openReader("b", racing);
      a.write("unsaved in a");

      const tab = watch(b);
      if (when === "after the reader reads storage") a.kill();
      await settleLocks();
      expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "unsaved in a" });
      expect(manager.holder(a.lock)).toBeNull();
    },
  );

  test("a decision that is superseded withdraws its queued request and hands nothing over", async () => {
    const a = await olderWindow("a");
    a.write("unsaved in a");
    const b = await openReader("b");

    const tab = watch(b);
    await settleLocks();
    tab.stop();
    await settleLocks();
    const waitingAfterStop = manager.waiting(a.lock);
    const seenAtStop = tab.seen.length;
    a.kill();
    await settleLocks();

    expect({ waitingAfterStop, more: tab.seen.length - seenAtStop }).toEqual({ waitingAfterStop: 0, more: 0 });
  });
});

describe("liveness that cannot be read", () => {
  test.each([
    ["the reader's page has no Web Locks", true, false],
    ["the writer's page had no Web Locks", false, true],
    ["neither page has Web Locks", false, false],
  ] as const)("%s: the entry is offered as unknown and stays stored", async (_case, writerLocks, readerLocks) => {
    const a = await olderWindow("a", { locks: writerLocks });
    a.write("unsaved in a");
    const b = await openReader("b", readerLocks ? "default" : null);

    const tab = watch(b);
    await settleLocks();
    tab.stop();

    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content, kept: stored()?.content }).toEqual({
      writer: "unknown",
      content: "unsaved in a",
      kept: "unsaved in a",
    });
  });

  test("an entry written before entries carried a stamp is read as a valid entry of unknown liveness", async () => {
    localStorage.setItem(
      KEY,
      JSON.stringify({ content: "from an older release", updatedAt: 1_700_000_000_000, path: PATH, sessionId: "older-release-load" }),
    );
    const b = await openReader("b");

    const read = b.mod.readEditorBuffer(PATH);
    const tab = watch(b);
    await settleLocks();

    expect({ read: read?.content, liveness: read?.liveness, writer: tab.last?.writer, kept: stored()?.content }).toEqual({
      read: "from an older release",
      liveness: undefined,
      writer: "unknown",
      kept: "from an older release",
    });
  });
});

describe("an entry the saved text holds", () => {
  test("is offered to no one and stays stored, whether its writer lives or not", async () => {
    const a = await olderWindow("a");
    a.write("saved since");
    const b = await openReader("b");
    const tab = watch(b, "saved since");
    await settleLocks();
    const whileAlive = { last: tab.last, kept: stored()?.content };
    a.kill();
    await settleLocks();

    expect({ whileAlive, afterKill: { last: tab.last, kept: stored()?.content } }).toEqual({
      whileAlive: { last: null, kept: "saved since" },
      afterKill: { last: null, kept: "saved since" },
    });
  });
});

// Discard, and a Restore whose copy was proved, consume the exact version
// offered: it is remembered on the page and listed for every other page, and
// the entry stays where it is.
describe("a consumed entry", () => {
  test("is not offered again on the page that consumed it, and stays stored", async () => {
    const a = await olderWindow("a");
    a.write("left by a");
    a.kill();
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    b.mod.consumeLegacyEntry(PATH, tab.last!.buffer);
    tab.stop();

    const again = watch(b);
    await settleLocks();
    expect({ offered: tab.seen.map((o) => o?.writer ?? null), again: again.seen, kept: stored()?.content }).toEqual({
      offered: ["gone"],
      again: [null],
      kept: "left by a",
    });
  });

  test("another entry storage holds by then is decided on its own: a live writer's is offered once it goes", async () => {
    const a = await olderWindow("a");
    a.write("left by a");
    a.kill();
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    const offer = tab.last!;
    tab.stop();
    const c = await olderWindow("c");
    c.write("unsaved in c");
    b.mod.consumeLegacyEntry(PATH, offer.buffer);

    const next = watch(b);
    await settleLocks();
    const whileAlive = next.last;
    c.kill();
    await settleLocks();

    expect({ whileAlive, kept: stored()?.content }).toEqual({ whileAlive: null, kept: "unsaved in c" });
    expect({ writer: next.last?.writer, content: next.last?.buffer.content }).toEqual({ writer: "gone", content: "unsaved in c" });
  });

  test("leaves a newer entry of the same writer offered", async () => {
    const a = await olderWindow("a", { locks: false });
    a.write("older text");
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    const offer = tab.last!;
    tab.stop();
    a.write("newer text of the same writer");
    b.mod.consumeLegacyEntry(PATH, offer.buffer);

    const next = watch(b);
    await settleLocks();
    expect({ writer: offer.writer, next: next.last?.buffer.content, stored: stored()?.content }).toEqual({
      writer: "unknown",
      next: "newer text of the same writer",
      stored: "newer text of the same writer",
    });
  });
});

describe("a decision that hears the entry change", () => {
  test("a reader that looked before the entry existed offers it once its writer goes, with no reload", async () => {
    const a = await olderWindow("a");
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    const atMount = { last: tab.last, waiting: manager.waiting(a.lock) };
    a.write("written after b looked");
    deliver();
    await settleLocks();
    const whileAlive = { last: tab.last, waiting: manager.waiting(a.lock) };
    a.kill();
    await settleLocks();

    expect({ atMount, whileAlive }).toEqual({ atMount: { last: null, waiting: 0 }, whileAlive: { last: null, waiting: 1 } });
    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "written after b looked" });
  });

  test("an entry replaced by a third window while the reader waits on the first is waited on in its place", async () => {
    const a = await olderWindow("a");
    const c = await olderWindow("c");
    a.write("unsaved in a");
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    c.write("unsaved in c");
    deliver();
    await settleLocks();
    const waiting = { a: manager.waiting(a.lock), c: manager.waiting(c.lock) };
    c.kill();
    await settleLocks();

    expect(waiting).toEqual({ a: 1, c: 1 });
    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "unsaved in c" });
  });

  test("a change by the writer the reader already waits on queues no second request", async () => {
    const a = await olderWindow("a");
    a.write("first text");
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    a.write("second text");
    deliver();
    await settleLocks();
    const waiting = manager.waiting(a.lock);
    a.kill();
    await settleLocks();

    expect(waiting).toBe(1);
    expect(tab.last?.buffer.content).toBe("second text");
  });

  test.each(["an older window removes it", "an older window restores it under its own live load", "a window of this release answers it"] as const)(
    "an offer is withdrawn when %s",
    async (how) => {
      const a = await olderWindow("a");
      a.write("left by a");
      a.kill();
      const b = await openReader("b");
      const c = await openReader("c");
      const tab = watch(b);
      await settleLocks();
      const offered = tab.last;
      if (how === "an older window removes it") {
        localStorage.removeItem(KEY);
        deliver();
      } else if (how === "an older window restores it under its own live load") {
        (await olderWindow("d")).write("left by a");
        deliver();
      } else {
        c.mod.consumeLegacyEntry(PATH, offered!.buffer);
        deliver(c, LEGACY_CONSUMED_KEY);
      }
      await settleLocks();

      expect({ offered: offered?.writer, now: tab.last }).toEqual({ offered: "gone", now: null });
    },
  );

  test("an offer shown as unknown whose entry gains the stamp is decided again", async () => {
    const a = await olderWindow("a");
    // Written before the older window's lock was granted, so unstamped; the
    // grant restamps it in place.
    a.write("written before the grant", { stamp: false, updatedAt: 5 });
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    const before = tab.last?.writer;
    a.write("written before the grant", { stamp: true, updatedAt: 5 });
    deliver();
    await settleLocks();
    const stamped = tab.last;
    a.kill();
    await settleLocks();

    expect({ before, stamped }).toEqual({ before: "unknown", stamped: null });
    expect(tab.last?.writer).toBe("gone");
  });

  test("an unstamped entry arriving by the event alone raises no offer", async () => {
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    const a = await olderWindow("a", { locks: false });
    a.write("written without Web Locks");
    deliver();
    await settleLocks();

    expect(tab.seen).toEqual([null]);
  });

  test("the storage listener goes with the decision", async () => {
    const b = await openReader("b");
    const before = b.page.counts.get("storage") ?? 0;
    const tab = watch(b);
    const during = b.page.counts.get("storage") ?? 0;
    tab.stop();
    const after = b.page.counts.get("storage") ?? 0;

    expect({ during: during - before, after: after - before }).toEqual({ during: 1, after: 0 });
  });
});

describe("pinned decision arms", () => {
  test("a lock manager that refuses the reader's request reads unknown, never gone", async () => {
    const a = await olderWindow("a");
    a.write("unsaved in a");
    const refusing: FakeLockClient = {
      query: () => Promise.reject(new DOMException("not fully active", "InvalidStateError")),
      request: (() => Promise.reject(new DOMException("not fully active", "InvalidStateError"))) as LockManager["request"],
    };
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const b = await openReader("b", refusing);
    const tab = watch(b);
    await settleLocks();

    expect(tab.seen.map((offer) => offer?.writer ?? null)).toEqual(["unknown"]);
  });

  test.each(["rewrote", "removed"] as const)("storage is read again when the writer goes: the writer %s its entry while the reader waited", async (how) => {
    const a = await olderWindow("a");
    a.write("first text");
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    // No event is delivered here: the reader learns of the change only by
    // reading storage at the writer's death.
    if (how === "rewrote") a.write("last text");
    else a.clear();
    a.kill();
    await settleLocks();

    expect(tab.last?.buffer.content ?? null).toBe(how === "rewrote" ? "last text" : null);
  });

  test("two decisions on one gone writer in the same instant both read gone, with nothing between", async () => {
    const a = await olderWindow("a");
    a.write("left by a");
    a.kill();
    const b = await openReader("b");
    const first = watch(b);
    const second = watch(b);
    await settleLocks();

    expect([first.seen.map((o) => o?.writer ?? null), second.seen.map((o) => o?.writer ?? null)]).toEqual([["gone"], ["gone"]]);
  });
});

describe("the fake lock manager", () => {
  test("an abort between the grant and the callback runs no callback, rejects, and releases", async () => {
    const fake = new FakeLockManager();
    void fake.client("holder").request("n", () => new Promise<void>(() => {}));
    await settleLocks();
    const controller = new AbortController();
    let ran = false;
    const outcome = fake.client("waiter").request("n", { signal: controller.signal }, () => { ran = true; }).then(() => "resolved", () => "rejected");
    // Ending the holder grants the waiter at once; its callback is still to run.
    fake.kill("holder");
    const granted = fake.holder("n");
    controller.abort();
    await settleLocks();
    expect(granted).toBe("waiter");

    expect({ ran, outcome: await outcome, holder: fake.holder("n") }).toEqual({ ran: false, outcome: "rejected", holder: null });
  });
});

describe("the listener's arms", () => {
  test("a snapshot without a held list reads as a refusal: a live writer's entry is offered as unknown", async () => {
    const a = await olderWindow("a");
    a.write("unsaved in live a");
    const plain = manager.client("b");
    const partial: FakeLockClient = {
      query: (() => Promise.resolve({})) as unknown as LockManager["query"],
      request: plain.request,
    };
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const b = await openReader("b", partial);
    const tab = watch(b);
    await settleLocks();

    expect({ seen: tab.seen.map((o) => o?.writer ?? null), holder: manager.holder(a.lock) }).toEqual({ seen: ["unknown"], holder: "a" });
  });

  test("a null-key event with localStorage unchanged keeps the unknown offer", async () => {
    const a = await olderWindow("a", { locks: false });
    a.write("left on plain http");
    const b = await openReader("b", null);
    const tab = watch(b);
    b.page.dispatchEvent(new StorageEvent("storage", { key: null }));
    await settleLocks();

    expect({ seen: tab.seen.map((o) => o?.writer ?? null), stored: stored()?.content }).toEqual({ seen: ["unknown"], stored: "left on plain http" });
  });

  test("an event for another store keeps the offer", async () => {
    const a = await olderWindow("a");
    a.write("left by a");
    a.kill();
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    // The entry leaves without its own event reaching b, then a
    // sessionStorage clear in a same-origin frame fires a null-key event.
    localStorage.removeItem(KEY);
    b.page.dispatchEvent(new StorageEvent("storage", { key: null, storageArea: sessionStorage }));
    await settleLocks();

    expect(tab.seen.map((o) => o?.writer ?? null)).toEqual(["gone"]);
  });

  test("a real clear of the store withdraws a shown offer", async () => {
    const a = await olderWindow("a");
    a.write("left by a");
    a.kill();
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    localStorage.clear();
    b.page.dispatchEvent(new StorageEvent("storage", { key: null }));
    await settleLocks();

    expect(tab.seen.map((o) => o?.writer ?? null)).toEqual(["gone", null]);
  });

  test("on an origin without Web Locks, an unknown offer is withdrawn when an older window restored the entry", async () => {
    const a = await olderWindow("a", { locks: false });
    a.write("left on plain http");
    const b = await openReader("b", null);
    const tab = watch(b);
    await settleLocks();
    // Restore in an older window stores the same text under its own load.
    (await olderWindow("c", { locks: false })).write("left on plain http");
    deliver();
    await settleLocks();

    expect(tab.seen.map((o) => o?.writer ?? null)).toEqual(["unknown", null]);
  });

  test("a shown offer is withdrawn when a writer already waited on replaces the entry", async () => {
    const w = await olderWindow("w");
    w.write("unsaved in w");
    const b = await openReader("b");
    const tab = watch(b);
    await settleLocks();
    const x = await olderWindow("x");
    x.write("left by x");
    x.kill();
    deliver();
    await settleLocks();
    const offered = tab.last?.buffer.content;
    w.write("unsaved in w again");
    deliver();
    await settleLocks();

    expect({ offered, last: tab.last, waiting: manager.waiting(w.lock) }).toEqual({ offered: "left by x", last: null, waiting: 1 });
  });

  test("an event that supersedes an unanswered first decision still hands the tab a decision", async () => {
    const a = await olderWindow("a");
    a.write("unsaved in live a");
    const b = await openReader("b");
    const tab = watch(b);
    // Before the mount decision's probe answers, a window without Web Locks
    // stores an unstamped entry.
    localStorage.setItem(KEY, JSON.stringify({ content: "unstamped text of x", updatedAt: 1, path: PATH, sessionId: "x-load" }));
    deliver();
    await settleLocks();

    expect(tab.seen.map((o) => (o ? `${o.writer}:${o.buffer.content}` : null))).toEqual(["unknown:unstamped text of x"]);
  });
});
