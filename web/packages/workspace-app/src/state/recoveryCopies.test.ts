// @vitest-environment jsdom
//
// The recovery-copy registry: what a tab's lifetime writes, under which key
// form, when its copy counts as stored, what a hide writes before and after
// it arms the doubt, what a wake check does with a copy id the page lost or
// the browser took back, what uncaptured editor input does to the status,
// what `preds` keeps naming, how a page with no lock manager or a failed one
// writes, what the 7-day TTL at app load removes, and what a close's discard
// removes and which writers its fence stops.
//
// Each page is loaded through `openPage` (fresh module instances over the one
// jsdom localStorage and one FakeLockManager), with fake timers for the
// 500 ms debounce. Storage is the real jsdom store; its writes, removals and
// reads are watched through Storage.prototype, where a test can also make
// one of them throw.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  beforeunload,
  closePages,
  copyPath,
  focus,
  freeze,
  hide,
  holdName,
  openPage,
  pagehide,
  pageshow,
  plantText,
  recoveryKeys,
  resume,
  settle,
  show,
  storageEvent,
  stored,
  type Page,
  type PageOptions,
} from "../__tests__/recoveryHarness";
import type { FileResponse } from "../api/types";
import { copyKey, copyPathPrefix, parseCopyKey, RECOVERY_BUDGET_UNITS } from "./recoveryCodec";
import type { DiscardCommit, VerifiedTarget } from "./recoveryCopies.svelte";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const OTHER = "notes/other.md";
const SAVED = "saved\n";
const DAY = 86_400_000;
const PREFIX = copyPathPrefix(copyPath(PATH));

let manager: FakeLockManager;

// ---------------------------------------------------------------------------
// Storage, watched. Every recovery write and removal records the window that
// held the key's id at that moment, so a pin can read who held a protected
// key's lock while it was written or removed.

interface Op {
  op: "set" | "remove";
  key: string;
  holder: string | null;
  value?: Record<string, unknown>;
  /// Whether the watched page's doubt was armed at the write.
  armed?: boolean;
}

let ops: Op[] = [];
/// Every key read through `getItem`, in order.
let reads: string[] = [];
let writeFault: ((key: string) => unknown) | null = null;
let removeFault: ((key: string) => boolean) | null = null;
let readFault: ((key: string) => boolean) | null = null;
/// What `getItem` answers for a key instead of what the store holds
/// (undefined: the store's answer; an exception: thrown).
let readOverride: ((key: string) => string | null | DOMException | undefined) | null = null;
/// The page whose doubt each write records.
let watched: Page | null = null;

function holderOf(key: string): string | null {
  const parts = parseCopyKey(key);
  return parts ? manager.holder(`chan:copy:${parts.id}`) : null;
}

function watchStorage(): void {
  const realSet = Storage.prototype.setItem;
  const realRemove = Storage.prototype.removeItem;
  const realGet = Storage.prototype.getItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    const fault = writeFault?.(key);
    if (fault !== undefined) throw fault;
    if (key.startsWith("chan:recovery:")) {
      let parsed: Record<string, unknown> | undefined;
      try {
        parsed = JSON.parse(value) as Record<string, unknown>;
      } catch {
        parsed = undefined;
      }
      ops.push({ op: "set", key, holder: holderOf(key), value: parsed, armed: watched?.copies.doubtArmed() });
    }
    realSet.call(this, key, value);
  });
  vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, key: string) {
    ops.push({ op: "remove", key, holder: holderOf(key) });
    if (removeFault?.(key)) return;
    realRemove.call(this, key);
  });
  vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, key: string) {
    reads.push(key);
    if (readFault?.(key)) throw new DOMException("the read failed", "UnknownError");
    const over = readOverride?.(key);
    // jsdom's DOMException is no Error instance: anything but a string or
    // null is thrown.
    if (over !== undefined && over !== null && typeof over !== "string") throw over;
    if (over !== undefined) return over;
    return realGet.call(this, key);
  });
}

const quota = (): DOMException => new DOMException("full", "QuotaExceededError");

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  ops = [];
  reads = [];
  writeFault = null;
  removeFault = null;
  readFault = null;
  readOverride = null;
  watched = null;
  vi.useFakeTimers();
  watchStorage();
});

afterEach(() => {
  writeFault = null;
  removeFault = null;
  readFault = null;
  readOverride = null;
  watched = null;
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

// ---------------------------------------------------------------------------
// Pages and tabs.

function load(id = "a", options: PageOptions = {}): Promise<Page> {
  return openPage(manager, id, options);
}

/// Seats one pane of file tabs on PATH (ids t1, t2, ...) over SAVED, and
/// lets the registry start their lifetimes, without awaiting a grant.
function seat(p: Page, ...tabs: Array<Partial<FileTab>>): void {
  if (tabs.length === 0) tabs = [{}];
  p.harness.resetLayout(
    tabs.map((t, i) => p.harness.fileTab({ id: `t${i + 1}`, path: PATH, content: SAVED, saved: SAVED, ...t })),
  );
  p.flush();
}

function tab(p: Page, id = "t1"): FileTab {
  const t = p.harness.readTab(id);
  if (!t) throw new Error(`no tab ${id}`);
  return t;
}

function life(p: Page, id = "t1"): string {
  return tab(p, id).tabLifetimeId;
}

/// The person's edit of the tab's whole text.
function type(p: Page, text: string, id = "t1"): void {
  p.tabs.setTabContentByPerson(tab(p, id), text);
  p.flush();
}

function status(p: Page, id = "t1") {
  return p.copies.copyStatus(life(p, id));
}

/// The recovery keys of `path`, sorted.
function keysOf(path = PATH): string[] {
  const prefix = copyPathPrefix(copyPath(path));
  return recoveryKeys().filter((k) => k.startsWith(prefix));
}

/// The one key of `path` whose copy holds `text`.
function keyHolding(text: string, path = PATH): string {
  const found = keysOf(path).filter((k) => stored(k)?.text === text);
  if (found.length !== 1) throw new Error(`${found.length} keys hold ${JSON.stringify(text)}`);
  return found[0]!;
}

function form(key: string): "protected" | "unprotected" | "unparsed" {
  const parts = parseCopyKey(key);
  if (!parts) return "unparsed";
  return parts.gen === null ? "protected" : "unprotected";
}

function idOf(key: string): string {
  return parseCopyKey(key)!.id;
}

function writesSince(mark: number): Op[] {
  return ops.slice(mark).filter((o) => o.op === "set");
}

function predKeys(key: string): Array<{ key: string; gen: number }> {
  return (stored(key)?.preds as Array<{ key: string; gen: number }> | undefined) ?? [];
}

/// How many requests the page sent for `name`.
function requestsFor(p: Page, name: string): number {
  return p.locks.requests.filter((r) => r.name === name).length;
}

/// Whether the page's doubt was armed as each request it sends for `name`
/// from now on went out, in order.
function armedAtRequests(p: Page, name: string): boolean[] {
  const armed: boolean[] = [];
  const requests = p.locks.requests;
  const push = requests.push.bind(requests);
  requests.push = (...items) => {
    for (const item of items) if (item.name === name) armed.push(p.copies.doubtArmed());
    return push(...items);
  };
  return armed;
}

/// A dirty tab of PATH holding `text`, its copy written and proved under its
/// protected key.
async function proved(text = "unsaved one", options: PageOptions = {}): Promise<{ p: Page; key: string }> {
  const p = await load("a", options);
  seat(p, { content: text });
  await settle(p);
  vi.advanceTimersByTime(500);
  await settle(p);
  return { p, key: keyHolding(text) };
}

// ---------------------------------------------------------------------------

describe("writes", () => {
  test("a first-attach choice whose text equals the saved text is needed, written and stored", async () => {
    const p = await load();
    seat(p, { doc: { state: "attached", peers: 0, firstAttachChoice: true } });
    await settle(p);
    vi.advanceTimersByTime(500);
    await settle(p);
    const key = keyHolding(SAVED);

    expect({ status: status(p), form: form(key) }).toEqual({
      status: { needed: true, stored: true, proved: true, pending: false, form: "text", failure: null, suspended: false, stranded: false },
      form: "protected",
    });
  });

  test("a missing file whose text equals its saved text is needed, written and stored", async () => {
    const p = await load();
    seat(p, { fileMissing: { path: PATH, fragment: null } });
    await settle(p);
    vi.advanceTimersByTime(500);
    await settle(p);

    expect({ needed: status(p).needed, stored: status(p).stored, keys: keysOf().map((k) => stored(k)?.text) }).toEqual({
      needed: true, stored: true, keys: [SAVED],
    });
  });

  test("an untouched load is not needed and writes nothing, by the debounce or on demand", async () => {
    const p = await load();
    seat(p);
    await settle(p);
    vi.advanceTimersByTime(5_000);
    const now = p.copies.storeCopyNow(life(p));
    const all = p.copies.storeAllCopiesNow();

    expect({ now: { needed: now.needed, stored: now.stored }, all, writes: writesSince(0), keys: recoveryKeys() }).toEqual({
      now: { needed: false, stored: false }, all: { allCopiesStored: true, failures: [] }, writes: [], keys: [],
    });
  });

  test("an erased key with the text unchanged is written again by storeCopyNow, with no typing", async () => {
    const { p, key } = await proved();
    localStorage.removeItem(key);
    const again = p.copies.storeCopyNow(life(p));

    expect({ stored: again.stored, failure: again.failure, text: stored(key)?.text, gen: stored(key)?.gen }).toEqual({
      stored: true, failure: null, text: "unsaved one", gen: 2,
    });
  });

  test("an erased key reads unstored at storeCopyNow when the store then refuses its rewrite", async () => {
    const { p, key } = await proved();
    localStorage.removeItem(key);
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    const again = p.copies.storeCopyNow(life(p));

    expect({ needed: again.needed, stored: again.stored, proved: again.proved, failure: again.failure }).toEqual({
      needed: true, stored: false, proved: false, failure: "quota",
    });
  });

  test("an erased key is written again at the storage event that reports it, with no typing", async () => {
    const { p, key } = await proved();
    const value = localStorage.getItem(key);
    localStorage.removeItem(key);
    storageEvent(p, key, value, null);
    p.flush();

    expect({ text: stored(key)?.text, stored: status(p).stored }).toEqual({ text: "unsaved one", stored: true });
  });

  test("a quota refusal at the same text clears the proof, and the earlier write stays", async () => {
    const p = await load();
    seat(p, { content: "unsaved one" });
    // Written before the id's grant: under its unprotected key.
    const pending = p.copies.storeCopyNow(life(p));
    const early = keyHolding("unsaved one");
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    await settle(p);

    expect({ pending: pending.stored, early: form(early), status: status(p), kept: recoveryKeys() }).toEqual({
      pending: true,
      early: "unprotected",
      status: { needed: true, stored: false, proved: false, pending: false, form: null, failure: "quota", suspended: false, stranded: false },
      kept: [early],
    });
  });

  test("a failed rewrite reads unstored and leaves the earlier write as it was", async () => {
    const { p, key } = await proved();
    const before = localStorage.getItem(key);
    type(p, "unsaved two");
    writeFault = (k) => (k.startsWith("chan:recovery:") ? new TypeError("refused") : undefined);
    const now = p.copies.storeCopyNow(life(p));

    expect({ stored: now.stored, failure: now.failure, kept: localStorage.getItem(key) === before }).toEqual({
      stored: false, failure: "error", kept: true,
    });
  });

  test.each([
    ["other bytes", (): string | null | DOMException => "not what was written", "error"],
    ["nothing", (): string | null | DOMException => null, "error"],
    ["a read the page may not make", (): string | null | DOMException => new DOMException("closed", "SecurityError"), "unavailable"],
  ] as const)("a write the store takes but reads back as %s reads unstored, refused for its reason", async (_name, answer, reason) => {
    const p = await load();
    seat(p, { content: "unsaved one" });
    await settle(p);
    readOverride = (k) => (k.startsWith(PREFIX) ? answer() : undefined);
    const now = p.copies.storeCopyNow(life(p));
    const later = status(p);
    readOverride = null;

    expect({
      now: { needed: now.needed, stored: now.stored, proved: now.proved, failure: now.failure },
      later: { stored: later.stored, failure: later.failure },
    }).toEqual({ now: { needed: true, stored: false, proved: false, failure: reason }, later: { stored: false, failure: reason } });
  });

  test.each([
    ["its protected key", async (): Promise<{ p: Page; key: string }> => proved()],
    ["the unprotected key it wrote before the grant", async (): Promise<{ p: Page; key: string }> => {
      const p = await load();
      seat(p, { content: "unsaved one" });
      p.copies.storeCopyNow(life(p));
      return { p, key: keyHolding("unsaved one") };
    }],
  ])("a newer write refused at quota leaves %s stored through the tab's close, its lock let go", async (_name, start) => {
    const { p, key } = await start();
    const bytes = localStorage.getItem(key);
    writeFault = (k) => (k.startsWith(PREFIX) ? quota() : undefined);
    // The grant's rewrite or a newer edit meets the full store.
    await settle(p);
    type(p, "unsaved two");
    const now = p.copies.storeCopyNow(life(p));
    p.harness.resetLayout([]);
    await settle(p);

    expect({
      failure: now.failure,
      kept: localStorage.getItem(key) === bytes,
      text: stored(key)?.text,
      held: p.locks.requests.filter((r) => r.name.startsWith("chan:copy:")).map((r) => manager.holder(r.name)),
    }).toEqual({ failure: "quota", kept: true, text: "unsaved one", held: [null] });
  });

  test("a proved key whose removal fails when the tab stops needing a copy is removed at the tab's close", async () => {
    const { p, key } = await proved();
    removeFault = (k) => k === key;
    tab(p).saved = "unsaved one";
    p.flush();
    const failed = localStorage.getItem(key) !== null;
    const needed = status(p).needed;
    removeFault = null;
    p.harness.resetLayout([]);
    p.flush();

    expect({ failed, needed, after: localStorage.getItem(key) }).toEqual({ failed: true, needed: false, after: null });
  });

  test.each([
    ["storeCopyNow", (p: Page): unknown => {
      const now = p.copies.storeCopyNowForTab("t1");
      return { needed: now.needed, stored: now.stored };
    }, { needed: true, stored: true }],
    ["storeAllCopiesNow", (p: Page): unknown => p.copies.storeAllCopiesNow(), { allCopiesStored: true, failures: [] }],
  ])("%s in the turn a tab opens, before its effects run, writes the tab's copy", async (_name, store, answered) => {
    const p = await load();
    p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: "typed at once", saved: SAVED })]);
    const answer = store(p);
    const keys = keysOf().map((k) => stored(k)?.text);
    p.flush();
    await settle(p);

    expect({ answer, keys, stored: status(p).stored }).toEqual({ answer: answered, keys: ["typed at once"], stored: true });
  });

  const SENTENCES = {
    quota: "Recovery copy not kept: this device's storage is full.",
    budget: "Recovery copy not kept: recovery copies already use the space this device allows them.",
    "too-large": "Recovery copy not kept: this text is too large to keep on this device.",
    unavailable: "Recovery copy not kept: this page cannot use device storage.",
    error: "Recovery copy not kept: device storage refused the write.",
  } as const;

  test.each(Object.keys(SENTENCES) as Array<keyof typeof SENTENCES>)("a write refused for %s says so, in its sentence", async (reason) => {
    let content = "unsaved one";
    if (reason === "budget") {
      // Another path's copy takes most of the budget; it is valid, so no
      // prune may remove it.
      plantText({ path: OTHER, id: "big", keyGen: 1, text: "x".repeat(RECOVERY_BUDGET_UNITS - 200_000) });
      content = "y".repeat(250_000);
    }
    if (reason === "too-large") content = "z".repeat(RECOVERY_BUDGET_UNITS + 1);
    const p = await load();
    if (reason === "quota") writeFault = (k) => (k.startsWith(PREFIX) ? quota() : undefined);
    if (reason === "unavailable") writeFault = (k) => (k.startsWith(PREFIX) ? new DOMException("closed", "SecurityError") : undefined);
    if (reason === "error") writeFault = (k) => (k.startsWith(PREFIX) ? new TypeError("refused") : undefined);
    seat(p, { content });
    await settle(p);
    const now = p.copies.storeCopyNow(life(p));

    expect({
      needed: now.needed,
      stored: now.stored,
      failure: now.failure,
      sentence: p.copies.COPY_FAILURE_SENTENCES[now.failure!],
      keys: keysOf(),
    }).toEqual({ needed: true, stored: false, failure: reason, sentence: SENTENCES[reason], keys: [] });
  });

  test("a stale high ledger is read again and the write goes through instead of refusing on budget", async () => {
    const big = plantText({ path: OTHER, id: "big", keyGen: 1, text: "x".repeat(RECOVERY_BUDGET_UNITS - 200_000) });
    const p = await load();
    // Another window removed it, and this page saw no event.
    localStorage.removeItem(big);
    seat(p, { content: "y".repeat(300_000) });
    await settle(p);
    const now = p.copies.storeCopyNow(life(p));

    expect({ stored: now.stored, failure: now.failure, keys: keysOf().length }).toEqual({ stored: true, failure: null, keys: 1 });
  });

  test("the stopping rule: with other keys filling the origin the write fails quota and touches no other key", async () => {
    const unrelated = plantText({ path: OTHER, id: "other", keyGen: 1, text: "kept as it is" });
    const unrelatedBytes = localStorage.getItem(unrelated)!;
    // jsdom's store holds 5,000,000 code units; this leaves less than the copy.
    localStorage.setItem("app:filler", "f".repeat(5_000_000 - 30_000 - unrelated.length - unrelatedBytes.length));
    const filler = localStorage.getItem("app:filler");
    const p = await load();
    seat(p, { content: "w".repeat(40_000) });
    await settle(p);
    const mark = ops.length;
    const now = p.copies.storeCopyNow(life(p));

    expect({
      stored: now.stored,
      failure: now.failure,
      filler: localStorage.getItem("app:filler") === filler,
      unrelated: localStorage.getItem(unrelated) === unrelatedBytes,
      removed: ops.slice(mark).filter((o) => o.op === "remove").map((o) => o.key),
    }).toEqual({ stored: false, failure: "quota", filler: true, unrelated: true, removed: [] });
  });

  test("the size prune removes only values no release writes, and keeps one of each other class", async () => {
    const unreadable = copyKey(copyPath(OTHER), "unreadable", 1);
    localStorage.setItem(unreadable, "whatever it holds");
    const legacy = "chan:editor-buffer:notes/legacy.md";
    localStorage.setItem(legacy, JSON.stringify({ content: "legacy", updatedAt: 1 }));
    const foreign = copyKey(copyPath(OTHER), "foreign", 1);
    localStorage.setItem(foreign, JSON.stringify({ format: 3, text: "a later format" }));
    const unknownKind = copyKey(copyPath(OTHER), "future", 1);
    localStorage.setItem(unknownKind, JSON.stringify({
      format: 2, kind: "future", root: "/w", draft: false, part: OTHER, id: "future", history: "h", gen: 1, preds: [],
      writtenAt: Date.now(), lock: false, lineage: [], unverifiedLost: [], text: "a kind this release does not know",
    }));
    const valid = plantText({ path: OTHER, id: "valid", keyGen: 1, text: "a valid copy" });
    const notJson = `${copyPathPrefix(copyPath(OTHER))}junk`;
    localStorage.setItem(notJson, "not json at all");
    const noFormat = copyKey(copyPath(OTHER), "noformat", 1);
    localStorage.setItem(noFormat, JSON.stringify({ text: "no format" }));
    const kept = [unreadable, legacy, foreign, unknownKind, valid];
    const before = kept.map((k) => localStorage.getItem(k));
    const p = await load();
    readFault = (k) => k === unreadable;
    let refused = false;
    // The first write of the tab's copy meets a full store: the registry
    // rescans, prunes and tries once more.
    writeFault = (k) => {
      if (!k.startsWith(PREFIX) || refused) return undefined;
      refused = true;
      return quota();
    };
    seat(p, { content: "unsaved one" });
    const now = p.copies.storeCopyNow(life(p));
    readFault = null;

    expect({ stored: now.stored, refused, kept: kept.map((k) => localStorage.getItem(k)), pruned: [notJson, noFormat].map((k) => localStorage.getItem(k)) }).toEqual({
      stored: true, refused: true, kept: before, pruned: [null, null],
    });
  });

  test("a tab that stops needing a copy removes its own keys and never another load's or another tab's", async () => {
    holdName(manager, "w", "chan:copy:theirs");
    const theirs = plantText({ path: PATH, id: "theirs", keyGen: null, text: "another load's protected copy" });
    const loose = plantText({ path: PATH, id: "loose", keyGen: 4, text: "another load's unprotected copy" });
    const others = [theirs, loose].map((k) => localStorage.getItem(k));
    const p = await load();
    seat(p, { content: "first tab" }, { id: "t2", content: "second tab" });
    await settle(p);
    vi.advanceTimersByTime(500);
    await settle(p);
    const mine = keyHolding("first tab");
    const sibling = keyHolding("second tab");
    tab(p).saved = "first tab";
    p.flush();

    expect({
      mine: localStorage.getItem(mine),
      sibling: stored(sibling)?.text,
      others: [theirs, loose].map((k) => localStorage.getItem(k)),
      needed: status(p).needed,
    }).toEqual({ mine: null, sibling: "second tab", others, needed: false });
  });
});

describe("keys and proofs", () => {
  test("a copy written while the id is pending is unprotected, written again protected after the grant, and the unprotected key then goes", async () => {
    const p = await load();
    seat(p, { content: "unsaved one" });
    p.copies.storeCopyNow(life(p));
    const early = keyHolding("unsaved one");
    const earlyValue = stored(early)!;
    await settle(p);
    const late = keyHolding("unsaved one");

    expect({
      early: { form: form(early), lock: earlyValue.lock, gen: earlyValue.gen },
      late: { form: form(late), lock: stored(late)!.lock, gen: stored(late)!.gen, id: idOf(late) === idOf(early), history: stored(late)!.history === earlyValue.history },
      preds: predKeys(late),
      earlyGone: localStorage.getItem(early),
      stored: status(p).stored,
    }).toEqual({
      early: { form: "unprotected", lock: false, gen: 1 },
      late: { form: "protected", lock: true, gen: 2, id: true, history: true },
      preds: [{ key: early, gen: 1 }],
      earlyGone: null,
      stored: true,
    });
  });

  test("typing within the debounce up to a hide is in the copy the hide writes", async () => {
    const { p, key } = await proved();
    type(p, "typed just before the hide");
    vi.advanceTimersByTime(200);
    hide(p);

    expect({ text: stored(key)?.text, stored: status(p).stored }).toEqual({ text: "typed just before the hide", stored: true });
  });

  test("a protected key is written only while this page holds chan:copy:<id>, across a grant, typing, a hide, a doubt and a lost id", async () => {
    const p = await load();
    seat(p, { content: "one" });
    p.copies.storeCopyNow(life(p));
    await settle(p);
    type(p, "two");
    vi.advanceTimersByTime(500);
    hide(p);
    show(p);
    await settle(p);
    pagehide(p, true);
    type(p, "three");
    freeze(p);
    const first = idOf(keysOf().find((k) => form(k) === "protected")!);
    manager.releaseAll("a");
    holdName(manager, "w", `chan:copy:${first}`);
    pageshow(p, true);
    await settle(p);
    type(p, "four");
    vi.advanceTimersByTime(500);
    await settle(p);
    p.copies.storeCopyNow(life(p));
    const protectedWrites = ops.filter((o) => o.op === "set" && form(o.key) === "protected");

    expect({
      writes: protectedWrites.length >= 3,
      holders: [...new Set(protectedWrites.map((o) => o.holder))],
      lostIdWrittenAfterRelease: protectedWrites.some((o) => idOf(o.key) === first && o.holder !== "a"),
    }).toEqual({ writes: true, holders: ["a"], lostIdWrittenAfterRelease: false });
  });
});

describe("the hide sequence and the doubt", () => {
  test("visibilitychange to hidden stores the copy and arms no doubt", async () => {
    const { p, key } = await proved();
    type(p, "typed");
    hide(p);

    expect({ text: stored(key)?.text, armed: p.copies.doubtArmed(), lifeGen: p.copies.lifeGen() }).toEqual({
      text: "typed", armed: false, lifeGen: 0,
    });
  });

  test.each([
    ["pagehide that may keep the page", (p: Page) => pagehide(p, true)],
    ["freeze", (p: Page) => freeze(p)],
  ])("a %s stores the copy under its protected key, then arms the doubt", async (_name, event) => {
    const { p, key } = await proved();
    type(p, "typed");
    const mark = ops.length;
    event(p);

    expect({
      writes: writesSince(mark).map((o) => ({ key: o.key, text: o.value?.text, holder: o.holder })),
      armed: p.copies.doubtArmed(),
      lifeGen: p.copies.lifeGen(),
    }).toEqual({ writes: [{ key, text: "typed", holder: "a" }], armed: true, lifeGen: 1 });
  });

  test("under the armed doubt a changed tab writes an unprotected copy under a fresh id of the same history naming its last proved key, and touches nothing protected", async () => {
    const { p, key } = await proved();
    pagehide(p, true);
    const provedGen = stored(key)!.gen as number;
    const provedBytes = localStorage.getItem(key);
    const mark = ops.length;
    type(p, "typed while in doubt");
    freeze(p);
    const doubtKey = keyHolding("typed while in doubt");
    const value = stored(doubtKey)!;

    expect({
      form: form(doubtKey),
      lock: value.lock,
      freshId: idOf(doubtKey) !== idOf(key),
      sameHistory: value.history === stored(key)!.history,
      namesProved: predKeys(doubtKey).some((x) => x.key === key && x.gen === provedGen),
      protectedTouched: ops.slice(mark).filter((o) => form(o.key) === "protected").map((o) => o.op),
      provedKept: localStorage.getItem(key) === provedBytes,
      stored: status(p).stored,
    }).toEqual({
      form: "unprotected", lock: false, freshId: true, sameHistory: true, namesProved: true, protectedTouched: [], provedKept: true, stored: true,
    });
  });

  test("a later event of the hide with no change writes nothing, after the arm and after a doubt write", async () => {
    const { p } = await proved();
    type(p, "typed");
    pagehide(p, true);
    const afterArm = ops.length;
    freeze(p);
    hide(p);
    const quiet = writesSince(afterArm).length;
    type(p, "typed again");
    freeze(p);
    const afterDoubtWrite = ops.length;
    hide(p);
    freeze(p);

    expect({ quiet, doubtWrites: writesSince(afterArm).length, after: writesSince(afterDoubtWrite).length }).toEqual({
      quiet: 0, doubtWrites: 1, after: 0,
    });
  });

  test.each([
    ["over the budget", "budget"],
    ["meeting a full store", "quota"],
  ] as const)("under the armed doubt a write %s fails as it stands, reading and removing no other key", async (_name, reason) => {
    // A value no release writes: a prune outside the doubt removes it.
    const disposable = `${copyPathPrefix(copyPath(OTHER))}junk`;
    localStorage.setItem(disposable, "not json at all");
    if (reason === "budget") plantText({ path: OTHER, id: "big", keyGen: 1, text: "x".repeat(RECOVERY_BUDGET_UNITS - 200_000) });
    const { p } = await proved();
    pagehide(p, true);
    type(p, reason === "budget" ? "y".repeat(250_000) : "typed while in doubt");
    if (reason === "quota") writeFault = (k) => (k.startsWith(PREFIX) ? quota() : undefined);
    const mark = ops.length;
    reads = [];
    freeze(p);
    const read = [...new Set(reads)];
    const now = status(p);

    expect({
      failure: now.failure,
      stored: now.stored,
      read,
      removed: ops.slice(mark).filter((o) => o.op === "remove").map((o) => o.key),
      disposable: localStorage.getItem(disposable),
    }).toEqual({ failure: reason, stored: false, read: [], removed: [], disposable: "not json at all" });
  });

  test("pagehide then beforeunload writes once", async () => {
    const { p } = await proved();
    type(p, "typed before leaving");
    const mark = ops.length;
    pagehide(p, false);
    beforeunload(p);

    expect(writesSince(mark).map((o) => o.value?.text)).toEqual(["typed before leaving"]);
  });

  test("a tab that turned fileMissing while hidden, with no local edit, is stored at the following pagehide", async () => {
    const p = await load();
    seat(p);
    await settle(p);
    hide(p);
    const atHide = recoveryKeys();
    tab(p).fileMissing = { path: PATH, fragment: null };
    p.flush();
    pagehide(p, true);

    expect({ atHide, after: keysOf().map((k) => stored(k)?.text), stored: status(p).stored }).toEqual({
      atHide: [], after: [SAVED], stored: true,
    });
  });

  test("once the check ends the doubt the tab writes its normal copy and removes the doubt keys, never asking for the doubt id's lock", async () => {
    const { p, key } = await proved();
    pagehide(p, true);
    type(p, "typed while in doubt");
    freeze(p);
    const doubtKey = keyHolding("typed while in doubt");
    pageshow(p, true);
    await settle(p);

    expect({
      armed: p.copies.doubtArmed(),
      keys: keysOf(),
      text: stored(key)?.text,
      lock: stored(key)?.lock,
      asked: p.locks.requests.some((r) => r.name === `chan:copy:${idOf(doubtKey)}`),
    }).toEqual({ armed: false, keys: [key], text: "typed while in doubt", lock: true, asked: false });
  });
});

describe("the doubt's end", () => {
  test("a doubt copy, then the id lost: the copy is written under the new id, the doubt key goes, and the lost key stays", async () => {
    const { p, key } = await proved();
    const lostBytes = localStorage.getItem(key);
    pagehide(p, true);
    type(p, "typed while in doubt");
    freeze(p);
    const doubtKey = keyHolding("typed while in doubt");
    manager.releaseAll("a");
    holdName(manager, "w", `chan:copy:${idOf(key)}`);
    pageshow(p, true);
    await settle(p);
    const now = keyHolding("typed while in doubt");

    expect({
      doubtKey: localStorage.getItem(doubtKey),
      lostKept: localStorage.getItem(key) === lostBytes,
      newId: ![idOf(key), idOf(doubtKey)].includes(idOf(now)),
      form: form(now),
      namesLost: predKeys(now).some((x) => x.key === key),
      stored: status(p).stored,
    }).toEqual({ doubtKey: null, lostKept: true, newId: true, form: "protected", namesLost: true, stored: true });
  });

  // A tab whose text the server confirmed, or that took the saved text,
  // during the doubt removed nothing then (nothing is deleted under a
  // doubt); its own keys must go once the check ends the doubt, or they
  // outlive the tab and a later load reads them.
  test("a tab that stops needing a copy during the doubt removes its own keys once the check ends it", async () => {
    const { p } = await proved();
    pagehide(p, true);
    type(p, "typed while in doubt");
    freeze(p);
    const during = keysOf().length;
    tab(p).saved = "typed while in doubt";
    p.flush();
    const whileArmed = keysOf().length;
    pageshow(p, true);
    await settle(p);

    expect({ during, whileArmed, after: keysOf(), needed: status(p).needed }).toEqual({ during: 2, whileArmed: 2, after: [], needed: false });
  });

  // A page in the back/forward cache sees no storage event, so a key
  // another window removed while it slept is found only by reading it.
  test("a proved key another window removed while the page slept is written again once the check ends the doubt", async () => {
    const { p, key } = await proved();
    pagehide(p, true);
    localStorage.removeItem(key);
    pageshow(p, true);
    await settle(p);

    expect({ armed: p.copies.doubtArmed(), text: stored(key)?.text, stored: status(p).stored }).toEqual({
      armed: false, text: "unsaved one", stored: true,
    });
  });

  test("a tab that went clean in a doubt that lost its id writes a doubt copy when it needs one again under the next doubt", async () => {
    const { p, key } = await proved();
    const lostId = idOf(key);
    pagehide(p, true);
    tab(p).saved = "unsaved one";
    p.flush();
    manager.releaseAll("a");
    holdName(manager, "w", `chan:copy:${lostId}`);
    pageshow(p, true);
    await settle(p);
    const settled = keysOf();
    pagehide(p, true);
    // The file is removed on disk: the same text is again the tab's only copy.
    tab(p).fileMissing = { path: PATH, fragment: null };
    p.flush();
    freeze(p);
    const doubtKeys = keysOf().filter((k) => k !== key);

    expect({
      settled,
      doubtCopies: doubtKeys.map((k) => ({ form: form(k), text: stored(k)?.text, fresh: idOf(k) !== lostId })),
      stored: status(p).stored,
    }).toEqual({ settled: [key], doubtCopies: [{ form: "unprotected", text: "unsaved one", fresh: true }], stored: true });
  });

  test("a doubt copy stays stored through the tab's close when the id is lost and the store refuses every rewrite under the new one", async () => {
    const { p, key } = await proved();
    pagehide(p, true);
    type(p, "typed while in doubt");
    freeze(p);
    const doubtKey = keyHolding("typed while in doubt");
    manager.releaseAll("a");
    holdName(manager, "w", `chan:copy:${idOf(key)}`);
    writeFault = (k) => (k.startsWith(PREFIX) ? quota() : undefined);
    pageshow(p, true);
    await settle(p);
    const failure = status(p).failure;
    p.harness.resetLayout([]);
    await settle(p);

    expect({ failure, doubtCopy: stored(doubtKey)?.text, lostKey: stored(key)?.text }).toEqual({
      failure: "quota", doubtCopy: "typed while in doubt", lostKey: "unsaved one",
    });
  });
});

describe("paths and roots", () => {
  test("a workspace window whose root has not arrived keeps the copy pending with no failure, and writes it once the root arrives", async () => {
    const p = await load("a", { root: null });
    seat(p, { content: "unsaved one" });
    await settle(p);
    vi.advanceTimersByTime(500);
    const waiting = p.copies.storeCopyNow(life(p));
    const keysWaiting = recoveryKeys();
    p.workspace.workspace.info = { root: "/w", label: "w" } as never;
    p.flush();
    vi.advanceTimersByTime(500);
    await settle(p);

    expect({
      waiting: { needed: waiting.needed, stored: waiting.stored, pending: waiting.pending, failure: waiting.failure },
      keysWaiting,
      after: keysOf().map((k) => stored(k)?.text),
      stored: status(p).stored,
    }).toEqual({
      waiting: { needed: true, stored: false, pending: true, failure: null }, keysWaiting: [], after: ["unsaved one"], stored: true,
    });
  });

  test("a rename writes the new path's copy naming the old key, then removes the old key", async () => {
    const { p, key } = await proved();
    tab(p).path = OTHER;
    p.flush();
    p.copies.storeCopyNow(life(p));
    const moved = keyHolding("unsaved one", OTHER);
    const order = ops.filter((o) => o.key === moved || o.key === key).map((o) => `${o.op} ${o.key === moved ? "new" : "old"}`);

    expect({ old: localStorage.getItem(key), names: predKeys(moved).some((x) => x.key === key), order: order.slice(-2) }).toEqual({
      old: null, names: true, order: ["set new", "remove old"],
    });
  });

  test("a rename and back, the old key's removal failing, writes the copy at its old key without naming that key as its own predecessor", async () => {
    const { p, key } = await proved();
    removeFault = (k) => k === key;
    tab(p).path = OTHER;
    p.flush();
    p.copies.storeCopyNow(life(p));
    const moved = keyHolding("unsaved one", OTHER);
    tab(p).path = PATH;
    p.flush();
    p.copies.storeCopyNow(life(p));
    removeFault = null;

    expect({
      text: stored(key)?.text,
      preds: predKeys(key).map((x) => (x.key === key ? "itself" : x.key === moved ? "moved" : x.key)),
      moved: localStorage.getItem(moved),
    }).toEqual({ text: "unsaved one", preds: ["moved"], moved: null });
  });

  test("a store another window cleared is written again at the storage event that says so", async () => {
    const p = await load();
    seat(p, { content: "first" }, { id: "t2", path: OTHER, content: "second" });
    await settle(p);
    localStorage.clear();
    storageEvent(p, null, null, null);
    p.flush();

    expect(recoveryKeys().map((k) => stored(k)?.text).sort()).toEqual(["first", "second"]);
  });
});

describe("the wake check", () => {
  test.each([
    ["pageshow", (p: Page) => pageshow(p, false)],
    ["resume", (p: Page) => resume(p)],
    ["visibilitychange to visible", (p: Page) => show(p)],
    ["focus", (p: Page) => focus(p)],
  ])("%s runs a check", async (_name, event) => {
    const { p } = await proved();
    const probes = (): number => p.locks.requests.filter((r) => r.ifAvailable && r.name.startsWith("chan:page:")).length;
    const before = probes();
    event(p);
    await settle(p);

    expect(probes()).toBe(before + 1);
  });

  test("a copy id lost while asleep re-keys the lifetime: the next write uses a new id, names the lost key, and the lost key stays", async () => {
    const { p, key } = await proved();
    const lostBytes = localStorage.getItem(key);
    const lostGen = stored(key)!.gen as number;
    const lostId = idOf(key);
    pagehide(p, true);
    manager.releaseAll("a");
    holdName(manager, "w", `chan:copy:${lostId}`);
    const mark = ops.length;
    pageshow(p, true);
    await settle(p);
    type(p, "typed after the wake");
    p.copies.storeCopyNow(life(p));
    const next = keyHolding("typed after the wake");

    expect({
      newId: idOf(next) !== lostId,
      form: form(next),
      namesLost: predKeys(next).some((x) => x.key === key && x.gen === lostGen),
      lostKept: localStorage.getItem(key) === lostBytes,
      lostTouched: ops.slice(mark).filter((o) => o.key === key).map((o) => o.op),
      holder: manager.holder(`chan:copy:${lostId}`),
      stored: status(p).stored,
    }).toEqual({ newId: true, form: "protected", namesLost: true, lostKept: true, lostTouched: [], holder: "w", stored: true });
  });

  // WebKit takes a cached page's granted locks back and rejects their
  // requests with an AbortError once the page wakes; its manager still works.
  test("a copy lock the browser takes back across the back/forward cache re-keys the tab onto a fresh protected id, and the page keeps using locks", async () => {
    const { p, key } = await proved();
    const lostId = idOf(key);
    const lostGen = stored(key)!.gen as number;
    pagehide(p, true);
    manager.evict("a");
    pageshow(p, true);
    await settle(p);
    type(p, "typed after the wake");
    vi.advanceTimersByTime(500);
    await settle(p);
    const next = keyHolding("typed after the wake");

    expect({
      lockFree: p.copies.lockFree(),
      failedMidLife: p.copies.failedMidLife(),
      armed: p.copies.doubtArmed(),
      form: form(next),
      newId: idOf(next) !== lostId,
      holder: manager.holder(`chan:copy:${idOf(next)}`),
      namesLost: predKeys(next).some((x) => x.key === key && x.gen === lostGen),
      lostKept: stored(key)?.text,
      stored: status(p).stored,
    }).toEqual({
      lockFree: false, failedMidLife: false, armed: false, form: "protected", newId: true, holder: "a", namesLost: true, lostKept: "unsaved one", stored: true,
    });
  });

  test("a copy lock the browser takes back while the doubt is armed is followed at once by a doubt copy of the text, never by trust in the lost key", async () => {
    const { p, key } = await proved();
    watched = p;
    pagehide(p, true);
    const mark = ops.length;
    manager.evict("a");
    await settle(p);
    const first = writesSince(mark)[0];

    expect({
      first: first && { form: form(first.key), text: first.value?.text, fresh: idOf(first.key) !== idOf(key), armed: first.armed },
      lockFree: p.copies.lockFree(),
      now: keysOf().filter((k) => k !== key).map((k) => ({ form: form(k), text: stored(k)?.text })),
      stored: status(p).stored,
    }).toEqual({
      first: { form: "unprotected", text: "unsaved one", fresh: true, armed: true },
      lockFree: false,
      now: [{ form: "protected", text: "unsaved one" }],
      stored: true,
    });
  });

  // WebKit also drops a cached page's queued requests, and rejects each
  // with an AbortError, never granted, once the page is shown again: a
  // claim waiting on a live writer's copy must wait on, not fail the page.
  test.each([
    ["before its wake check ends", false],
    ["after its wake check ends", true],
  ])("a claim queued on a live writer's copy whose request the browser drops across the back/forward cache, rejected %s, waits on with locks working and claims the copy once the writer closes", async (_when, late) => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { key } = await proved();
    const name = `chan:copy:${idOf(key)}`;
    const b = await load("b");
    seat(b);
    await settle(b);
    const before = { offers: b.offers.copyOffers(life(b)), waiting: manager.waiting(name), asked: requestsFor(b, name) };

    const sent = armedAtRequests(b, name);
    pagehide(b, true);
    manager.evict("b");
    const drop = manager.evictQueued("b");
    const dropped = { waiting: manager.waiting(name) };
    pageshow(b, true);
    let armedAtDrop: boolean | null = null;
    if (!late) {
      drop();
      queueMicrotask(() => (armedAtDrop = b.copies.doubtArmed()));
    }
    await settle(b);
    if (late) {
      armedAtDrop = b.copies.doubtArmed();
      drop();
      await settle(b);
    }
    const woken = {
      armedAtDrop,
      armed: b.copies.doubtArmed(),
      lockFree: b.copies.lockFree(),
      failedMidLife: b.copies.failedMidLife(),
      warned: warn.mock.calls.length,
      offers: b.offers.copyOffers(life(b)),
      sent: [...sent],
      waiting: manager.waiting(name),
      holder: manager.holder(name),
    };

    type(b, "typed in b");
    vi.advanceTimersByTime(500);
    await settle(b);
    const edit = keyHolding("typed in b");
    const written = { form: form(edit), holder: manager.holder(`chan:copy:${idOf(edit)}`) };

    manager.kill("a");
    await settle(b);

    expect({
      before,
      dropped,
      woken,
      written,
      claimed: manager.holder(name),
      offers: b.offers.copyOffers(life(b)).map((o) => ({ key: o.key, source: o.source, text: o.text, writer: o.writer })),
      lockFree: b.copies.lockFree(),
    }).toEqual({
      before: { offers: [], waiting: 1, asked: 2 },
      dropped: { waiting: 0 },
      woken: {
        armedAtDrop: !late, armed: false, lockFree: false, failedMidLife: false, warned: 0, offers: [], sent: [false], waiting: 1, holder: "a",
      },
      written: { form: "protected", holder: "b" },
      claimed: "b",
      offers: [{ key, source: "claim", text: "unsaved one", writer: "gone" }],
      lockFree: false,
    });
  });
});

describe("uncaptured input", () => {
  /// Registers the tab's flush with a hold that answers through `answer`.
  function register(p: Page, answer: () => boolean, id = "t1"): () => void {
    return p.tabs.registerPendingEditFlush(id, { send() {}, hold: answer });
  }

  test.each([
    ["throws", (): boolean => {
      throw new Error("the drain failed");
    }],
    ["reports input it could not read", (): boolean => true],
  ])("a hold that %s leaves the tab needed, unstored, failing on input, and allCopiesStored false", async (_name, answer) => {
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    const p = await load();
    seat(p);
    await settle(p);
    register(p, answer);
    const flushed = p.copies.flushEditsToRecovery();
    const now = status(p);

    expect({
      flushed,
      now: { needed: now.needed, stored: now.stored, failure: now.failure },
      sentence: p.copies.COPY_FAILURE_SENTENCES.input,
    }).toEqual({
      flushed: { allCopiesStored: false, failures: [{ lifetime: life(p), failure: "input" }] },
      now: { needed: true, stored: false, failure: "input" },
      sentence: "Recovery copy may be missing your latest input: the editor could not read it in time.",
    });
    errors.mockRestore();
  });

  test.each([
    ["storeCopyNow", (p: Page) => void p.copies.storeCopyNow(life(p))],
    ["visibilitychange to visible", (p: Page) => show(p)],
    ["pageshow", (p: Page) => pageshow(p, false)],
    ["debounce", (p: Page) => {
      type(p, "typed after");
      vi.advanceTimersByTime(500);
    }],
  ])("the next %s whose hold reads all the input clears it", async (_name, trigger) => {
    const { p } = await proved();
    let unread = true;
    register(p, () => unread);
    p.copies.flushEditsToRecovery();
    const before = status(p).failure;
    unread = false;
    await settle(p);
    // Nothing reads the editor again until a trigger runs its hold.
    const idle = status(p).failure;
    trigger(p);
    await settle(p);
    const after = status(p);

    expect({ before, idle, after: { needed: after.needed, stored: after.stored, failure: after.failure } }).toEqual({
      before: "input", idle: "input", after: { needed: true, stored: true, failure: null },
    });
  });

  test("beside a write the store refuses, the storage reason shows instead of input", async () => {
    const { p } = await proved();
    register(p, () => true);
    type(p, "typed");
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    const flushed = p.copies.flushEditsToRecovery();

    expect({ flushed, failure: status(p).failure }).toEqual({
      flushed: { allCopiesStored: false, failures: [{ lifetime: life(p), failure: "quota" }] }, failure: "quota",
    });
  });

  test("inputUncaptured reads the record beside a refusal the status names and before the lifetime starts, reading no storage, until a hold reads the input", async () => {
    const { p } = await proved();
    register(p, () => true);
    type(p, "typed");
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    p.copies.flushEditsToRecovery();
    const opened = p.harness.fileTab({ id: "t2", path: OTHER, content: SAVED, saved: SAVED });
    p.harness.resetLayout([tab(p), opened]);
    p.copies.noteInputHold("t2", true);
    const mark = ops.length;
    const readMark = reads.length;
    const held = [p.copies.inputUncaptured(life(p)), p.copies.inputUncaptured(opened.tabLifetimeId)];
    const touched = { ops: ops.slice(mark), reads: reads.slice(readMark) };
    const failures = [status(p).failure, p.copies.copyStatus(opened.tabLifetimeId).failure];
    p.copies.noteInputHold("t1", false);
    p.copies.noteInputHold("t2", false);

    expect({
      held,
      touched,
      failures,
      read: [p.copies.inputUncaptured(life(p)), p.copies.inputUncaptured(opened.tabLifetimeId)],
    }).toEqual({ held: [true, true], touched: { ops: [], reads: [] }, failures: ["quota", null], read: [false, false] });
  });

  test("a tab whose input stays unread and whose copy is current writes no doubt copy at a trailing freeze", async () => {
    const { p } = await proved();
    register(p, () => true);
    pagehide(p, true);
    const mark = ops.length;
    freeze(p);

    expect({ writes: writesSince(mark).length, failure: status(p).failure, armed: p.copies.doubtArmed() }).toEqual({
      writes: 0, failure: "input", armed: true,
    });
  });

  test("a tab whose editor unmounted, with no flush registered, clears it", async () => {
    const { p } = await proved();
    const unregister = register(p, () => true);
    p.copies.flushEditsToRecovery();
    const before = status(p).failure;
    unregister();
    const now = p.copies.storeCopyNow(life(p));

    expect({ before, now: { stored: now.stored, failure: now.failure } }).toEqual({ before: "input", now: { stored: true, failure: null } });
  });
});

describe("preds", () => {
  test("a removal that fails, then an in-place write at the next generation, still names the old key, and a reload does not offer it", async () => {
    const p = await load();
    seat(p, { content: "one" });
    p.copies.storeCopyNow(life(p));
    const early = keyHolding("one");
    removeFault = (k) => k === early;
    await settle(p);
    type(p, "two");
    p.copies.storeCopyNow(life(p));
    const late = keyHolding("two");
    const lateValue = stored(late)!;
    // The page crashes; another loads the file.
    manager.kill("a");
    const b = await load("b");
    b.harness.resetLayout([b.harness.fileTab({ id: "b1", path: PATH, content: SAVED, saved: SAVED })]);
    await settle(b);
    const offered = b.offers.copyOffers(b.harness.readTab("b1")!.tabLifetimeId).map((o) => ({ key: o.key, text: o.text }));

    expect({
      earlyKept: localStorage.getItem(early) !== null,
      gen: lateValue.gen,
      inPlace: form(late),
      names: predKeys(late),
      offered,
    }).toEqual({ earlyKept: true, gen: 3, inPlace: "protected", names: [{ key: early, gen: 1 }], offered: [{ key: late, text: "two" }] });
  });
});

describe("no lock manager", () => {
  test("every key this page writes is unprotected, and no protected key is removed", async () => {
    const theirs = plantText({ path: PATH, id: "theirs", keyGen: null, text: "an old protected copy", writtenAt: Date.now() - 8 * DAY });
    const theirsBytes = localStorage.getItem(theirs);
    const p = await load("a", { locks: null });
    seat(p, { content: "one" });
    await settle(p);
    vi.advanceTimersByTime(500);
    type(p, "two");
    vi.advanceTimersByTime(500);
    tab(p).saved = "two";
    p.flush();

    expect({
      forms: [...new Set(ops.filter((o) => o.op === "set" && o.key !== theirs).map((o) => form(o.key)))],
      theirs: localStorage.getItem(theirs) === theirsBytes,
      removedProtected: ops.filter((o) => o.op === "remove" && form(o.key) === "protected").map((o) => o.key),
      left: keysOf(),
    }).toEqual({ forms: ["unprotected"], theirs: true, removedProtected: [], left: [theirs] });
  });

  test("a manager that fails mid-life moves every lifetime to a fresh unprotected id and removes no protected key", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const p = await load();
    seat(p, { content: "first" }, { id: "t2", path: OTHER, content: "second" });
    await settle(p);
    vi.advanceTimersByTime(500);
    await settle(p);
    const before = [keyHolding("first"), keyHolding("second", OTHER)];
    const bytes = before.map((k) => localStorage.getItem(k));
    p.faults.request = "throw";
    focus(p);
    await settle(p);
    const asked = p.locks.requests.length;
    type(p, "first again");
    type(p, "second again", "t2");
    vi.advanceTimersByTime(500);
    await settle(p);
    const after = [keyHolding("first again"), keyHolding("second again", OTHER)];

    expect({
      warned: warn.mock.calls.length > 0,
      forms: after.map(form),
      fresh: after.map((k, i) => idOf(k) !== idOf(before[i]!)),
      names: after.map((k, i) => predKeys(k).some((x) => x.key === before[i])),
      kept: before.map((k, i) => localStorage.getItem(k) === bytes[i]),
      copyRequests: p.locks.requests.slice(asked).filter((r) => r.name.startsWith("chan:copy:")).length,
      lockFree: p.copies.lockFree(),
    }).toEqual({
      warned: true, forms: ["unprotected", "unprotected"], fresh: [true, true], names: [true, true], kept: [true, true], copyRequests: 0, lockFree: true,
    });
  });

  test.each([
    ["its wake check's probe throws", (p: Page) => {
      p.faults.request = "throw";
      pageshow(p, true);
    }],
    ["a request throws while the doubt is armed", (p: Page) => {
      p.faults.request = "throw";
      // A tab opened during the doubt asks for its copy id.
      p.harness.resetLayout([tab(p), p.harness.fileTab({ id: "t2", path: OTHER, content: SAVED, saved: SAVED })]);
      p.flush();
    }],
    ["a request throws while the wake check waits on its probes", (p: Page) => {
      pageshow(p, true);
      p.faults.request = "throw";
      p.harness.resetLayout([tab(p), p.harness.fileTab({ id: "t2", path: OTHER, content: SAVED, saved: SAVED })]);
      p.flush();
    }],
  ])("a manager that fails while a doubt is armed (%s) ends the doubt and is asked nothing more: later writes go out unprotected, superseded ones go, and no protected key is removed", async (_name, fail) => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { p, key } = await proved();
    const bytes = localStorage.getItem(key);
    pagehide(p, true);
    type(p, "typed while in doubt");
    freeze(p);
    const doubtKey = keyHolding("typed while in doubt");
    const mark = ops.length;
    const events: string[] = [];
    p.copies.onLifetimeChange((event) => events.push(event));
    const genBefore = p.copies.lifeGen();
    fail(p);
    await settle(p);
    const armed = p.copies.doubtArmed();
    const queries = p.locks.queries;
    pageshow(p, true);
    focus(p);
    await settle(p);
    const asked = p.locks.queries - queries;
    type(p, "typed after the failure");
    vi.advanceTimersByTime(500);
    await settle(p);
    const after = keyHolding("typed after the failure");
    const left = keysOf();
    tab(p).saved = "typed after the failure";
    p.flush();

    expect({
      warned: warn.mock.calls.length > 0,
      armed,
      events: events.filter((e) => e !== "stored"),
      genPassed: p.copies.lifeGen() > genBefore,
      asked,
      lockFree: p.copies.lockFree(),
      form: form(after),
      fresh: ![idOf(key), idOf(doubtKey)].includes(idOf(after)),
      left,
      kept: localStorage.getItem(key) === bytes,
      removedProtected: ops.slice(mark).filter((o) => o.op === "remove" && form(o.key) === "protected").map((o) => o.key),
      clean: keysOf(),
    }).toEqual({
      warned: true, armed: false, events: ["lock-failed"], genPassed: true, asked: 0, lockFree: true, form: "unprotected", fresh: true, left: [after, key].sort(), kept: true, removedProtected: [], clean: [key],
    });
  });
});

describe("the TTL at app load", () => {
  const OLD = (): number => Date.now() - 7 * DAY - 1;

  test("a protected key older than 7 days is removed under a granted ifAvailable hold, which is then let go", async () => {
    const key = plantText({ path: OTHER, id: "old", keyGen: null, text: "old", writtenAt: OLD() });
    const p = await load();

    expect({
      gone: localStorage.getItem(key),
      asked: p.locks.requests.filter((r) => r.name === "chan:copy:old"),
      removedHolding: ops.filter((o) => o.op === "remove" && o.key === key).map((o) => o.holder),
      holder: manager.holder("chan:copy:old"),
    }).toEqual({
      gone: null, asked: [{ name: "chan:copy:old", ifAvailable: true, signal: false }], removedHolding: ["a"], holder: null,
    });
  });

  test("an old protected key whose value changes before the grant is kept", async () => {
    const key = plantText({ path: OTHER, id: "old", keyGen: null, text: "old", writtenAt: OLD() });
    const p = await load("a", { install: false });
    p.install();
    plantText({ path: OTHER, id: "old", keyGen: null, text: "rewritten by its holder", writtenAt: OLD() });
    await settle(p);

    expect(stored(key)?.text).toBe("rewritten by its holder");
  });

  test.each([
    ["while the doubt is armed", true, async (p: Page) => pagehide(p, true)],
    ["after an arm whose check has ended the doubt", false, async (p: Page) => {
      pagehide(p, true);
      pageshow(p, true);
      await settle(p);
    }],
  ])("an old protected key whose ifAvailable grant reaches the page %s is kept, and the hold let go", async (_name, inDoubt, between) => {
    const key = plantText({ path: OTHER, id: "old", keyGen: null, text: "old", writtenAt: OLD() });
    const p = await load("a", { install: false });
    let grant!: () => void;
    p.faults.late = { names: (n) => n === "chan:copy:old", until: new Promise<void>((resolve) => (grant = resolve)) };
    p.install();
    await settle(p);
    await between(p);
    const armed = p.copies.doubtArmed();
    grant();
    await settle(p);

    expect({
      text: stored(key)?.text,
      asked: p.locks.requests.filter((r) => r.name === "chan:copy:old").length,
      removed: ops.filter((o) => o.op === "remove" && o.key === key).length,
      armed,
      holder: manager.holder("chan:copy:old"),
    }).toEqual({ text: "old", asked: 1, removed: 0, armed: inDoubt, holder: null });
  });

  test("an old protected key whose id another window holds is kept", async () => {
    holdName(manager, "w", "chan:copy:old");
    const key = plantText({ path: OTHER, id: "old", keyGen: null, text: "old", writtenAt: OLD() });
    const bytes = localStorage.getItem(key);
    await load();

    expect(localStorage.getItem(key)).toBe(bytes);
  });

  test("an old unprotected key is removed by its key, with no lock asked for", async () => {
    const key = plantText({ path: OTHER, id: "old", keyGen: 3, text: "old", writtenAt: OLD() });
    const p = await load();

    expect({ gone: localStorage.getItem(key), asked: p.locks.requests.filter((r) => r.name === "chan:copy:old").length }).toEqual({ gone: null, asked: 0 });
  });

  test("a key exactly 7 days old is kept", async () => {
    const key = plantText({ path: OTHER, id: "edge", keyGen: 3, text: "seven days", writtenAt: Date.now() - 7 * DAY });
    await load();

    expect(stored(key)?.text).toBe("seven days");
  });

  test("unreadable, legacy and foreign-format values are never removed, however old", async () => {
    const unreadable = copyKey(copyPath(OTHER), "unreadable", 2);
    localStorage.setItem(unreadable, JSON.stringify({ format: 2, kind: "text", writtenAt: OLD() }));
    const legacy = "chan:editor-buffer:notes/legacy.md";
    localStorage.setItem(legacy, JSON.stringify({ content: "legacy", updatedAt: OLD(), sessionId: "s" }));
    const foreign = copyKey(copyPath(OTHER), "foreign", 2);
    localStorage.setItem(foreign, JSON.stringify({ format: 3, writtenAt: OLD(), text: "a later format" }));
    const before = [unreadable, legacy, foreign].map((k) => localStorage.getItem(k));
    readFault = (k) => k === unreadable;
    await load();
    readFault = null;

    expect([unreadable, legacy, foreign].map((k) => localStorage.getItem(k))).toEqual(before);
  });

  test("an old copy this version cannot check is removed by the TTL when its envelope reads", async () => {
    const key = copyKey(copyPath(OTHER), "future", 2);
    localStorage.setItem(key, JSON.stringify({
      format: 2, kind: "future", root: "/w", draft: false, part: OTHER, id: "future", history: "h", gen: 2, preds: [],
      writtenAt: OLD(), lock: false, lineage: [], unverifiedLost: [], text: "old",
    }));
    await load();

    expect(localStorage.getItem(key)).toBeNull();
  });

  test("with no lock manager no protected key is removed, and an old unprotected key still is", async () => {
    const prot = plantText({ path: OTHER, id: "old", keyGen: null, text: "old", writtenAt: OLD() });
    const loose = plantText({ path: OTHER, id: "loose", keyGen: 3, text: "old", writtenAt: OLD() });
    await load("a", { locks: null });

    expect({ prot: stored(prot)?.text, loose: localStorage.getItem(loose) }).toEqual({ prot: "old", loose: null });
  });

  test("an old unprotected key goes by its exact key, and its id's protected key stays with its live holder", async () => {
    holdName(manager, "w", "chan:copy:x");
    const old = plantText({ path: OTHER, id: "x", keyGen: 1, history: "h", text: "old", writtenAt: OLD() });
    const live = plantText({ path: OTHER, id: "x", keyGen: null, history: "h", gen: 2, text: "live" });
    await load();

    expect({ old: localStorage.getItem(old), live: stored(live)?.text }).toEqual({ old: null, live: "live" });
  });
});

describe("a hub tab", () => {
  // A hub tab saves classically and its own save never empties its queue,
  // so the queue is no term of needsCopy: a saved hub tab keeps no copy.
  test("saved with edits still queued under its allocator is not needed, and keeps no copy", async () => {
    localStorage.setItem("chan.replica", "1");
    const p = await load();
    seat(p);
    p.tabDocs.configureTabDocs({
      liveTab: (tabId) => p.tabs.liveFileTabById(tabId) ?? undefined,
      setContent: p.tabs.setTabContent,
      setCaret: p.tabs.setTabCaret,
    });
    const end = p.tabDocs.installTabDoc(tab(p), {
      path: PATH, content: SAVED, mtime: 1, authority_version: 3, authority_epoch: "e1", max_editable_bytes: 1_000_000,
    } as FileResponse);
    type(p, "typed through the hub\n");
    const queued = p.replica.queueOf(p.tabDocs.hubFor("t1")!.replica()).length;
    tab(p).saved = tab(p).content;
    p.flush();

    expect({ end, queued: queued > 0, needed: status(p).needed, keys: keysOf() }).toEqual({ end: "created", queued: true, needed: false, keys: [] });
  });
});

// ---------------------------------------------------------------------------
// A close's discard: the page frozen for one close operation, its targets
// read, then committed in one turn, as the close's controller runs them.

describe("a close's discard", () => {
  const OP = "op-1";
  const DOC = "doc-1";
  const THIRD = "notes/third.md";

  /// The close controller as a page's registry reads it: the operation the
  /// page is frozen for (null: not frozen), and the lifetimes its barrier
  /// covers.
  interface Barrier {
    frozen: { operationId: string; documentId: string } | null;
    covers: (lifetime: string) => boolean;
  }

  function freezeFor(p: Page, operationId = OP, documentId = DOC): Barrier {
    const barrier: Barrier = { frozen: { operationId, documentId }, covers: () => false };
    p.copies.registerCloseBarrier({ frozenFor: () => barrier.frozen, covers: (l) => barrier.covers(l) });
    return barrier;
  }

  function targetsOf(p: Page, ids: string[] = ["t1"], op = OP): VerifiedTarget[] {
    return p.copies.prepareDiscard(op, ids.map((id) => life(p, id)));
  }

  test("a save settling after a freeze keeps the copy the host was promised", async () => {
    const { p, key } = await proved();
    const before = localStorage.getItem(key);
    const barrier = freezeFor(p);
    barrier.covers = (id) => id === life(p);
    tab(p).saved = tab(p).content;
    await settle(p);
    expect(before).not.toBeNull();
    expect(localStorage.getItem(key)).toBe(before);
  });

  /// Reads the targets of the tabs `ids` and commits their discard now.
  function discard(p: Page, ids: string[] = ["t1"], op = OP): DiscardCommit {
    return p.copies.commitDiscard(op, DOC, p.copies.documentEditRevision(), targetsOf(p, ids, op));
  }

  /// Tabs of PATH, OTHER and THIRD (t1, t2, t3) holding `texts`, each copy
  /// written and proved under its protected key.
  async function provedTabs(...texts: string[]): Promise<{ p: Page; keys: string[] }> {
    const paths = [PATH, OTHER, THIRD];
    const p = await load();
    seat(p, ...texts.map((content, i) => ({ id: `t${i + 1}`, path: paths[i], content })));
    await settle(p);
    vi.advanceTimersByTime(500);
    await settle(p);
    return { p, keys: texts.map((text, i) => keyHolding(text, paths[i])) };
  }

  /// A proved tab of PATH whose copy a close discarded: frozen for OP, its
  /// key removed and its lifetime fenced.
  async function discarded(): Promise<{ p: Page; key: string; value: string; targets: VerifiedTarget[]; barrier: Barrier }> {
    const { p, key } = await proved();
    const value = localStorage.getItem(key)!;
    const barrier = freezeFor(p);
    const targets = targetsOf(p);
    const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);
    expect(commit).toEqual({ aborted: null, results: [{ tabLifetimeId: life(p), status: "success" }] });
    return { p, key, value, targets, barrier };
  }

  function removedSince(mark: number): string[] {
    return ops.slice(mark).filter((o) => o.op === "remove").map((o) => o.key).sort();
  }

  describe("prepareDiscard", () => {
    test("reads each open target as it stands, names no key whose proof the text outran, skips one not open, and writes, removes and fences nothing", async () => {
      const { p, keys } = await provedTabs("first", "second");
      type(p, "typed one");
      p.copies.storeCopyNow(life(p));
      type(p, "typed after its write", "t2");
      const mark = ops.length;
      const targets = p.copies.prepareDiscard(OP, [life(p), life(p, "t2"), "not-open"]);

      expect({
        targets,
        touched: ops.slice(mark),
        fenced: [p.copies.isWriteFenced(life(p)), p.copies.isWriteFenced(life(p, "t2"))],
      }).toEqual({
        targets: [
          { tabId: "t1", tabLifetimeId: life(p), localEditRevision: 1, copyId: idOf(keys[0]!), storageKey: keys[0], revision: stored(keys[0]!)!.gen },
          { tabId: "t2", tabLifetimeId: life(p, "t2"), localEditRevision: 1, copyId: idOf(keys[1]!), storageKey: null, revision: stored(keys[1]!)!.gen },
        ],
        touched: [],
        fenced: [false, false],
      });
    });

    test("reads a tab opened in this turn, before its lifetime starts here, with no copy id, no key and generation 0; its discard fences it, and its lifetime then writes nothing", async () => {
      const { p } = await provedTabs("first");
      const opened = p.harness.fileTab({ id: "t2", path: OTHER, content: "unsaved second", saved: SAVED });
      p.harness.resetLayout([tab(p), opened]);
      const targets = p.copies.prepareDiscard(OP, [opened.tabLifetimeId]);
      freezeFor(p);
      const mark = ops.length;
      const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);
      await settle(p);
      vi.advanceTimersByTime(500);
      await settle(p);

      expect({
        targets,
        commit,
        touched: ops.slice(mark),
        fenced: p.copies.isWriteFenced(opened.tabLifetimeId),
        needed: status(p, "t2").needed,
      }).toEqual({
        targets: [{ tabId: "t2", tabLifetimeId: opened.tabLifetimeId, localEditRevision: 0, copyId: null, storageKey: null, revision: 0 }],
        commit: { aborted: null, results: [{ tabLifetimeId: opened.tabLifetimeId, status: "success" }] },
        touched: [],
        fenced: true,
        needed: true,
      });
    });

    test("names for each target the copy fields copyFieldsOf reads, which reads no storage and records no read, so a read of them before the commit leaves it to go through", async () => {
      const { p, keys } = await provedTabs("first", "second");
      type(p, "typed after its write", "t2");
      const opened = p.harness.fileTab({ id: "t3", path: THIRD, content: "unsaved third", saved: SAVED });
      p.harness.resetLayout([tab(p), tab(p, "t2"), opened]);
      const ids = [life(p), life(p, "t2"), opened.tabLifetimeId];
      freezeFor(p);
      const targets = p.copies.prepareDiscard(OP, ids);
      const mark = ops.length;
      const readMark = reads.length;
      const fields = [...ids, "not-open"].map((id) => p.copies.copyFieldsOf(id));
      const touched = { ops: ops.slice(mark), reads: reads.slice(readMark) };
      const expected = [
        { copyId: idOf(keys[0]!), storageKey: keys[0], revision: stored(keys[0]!)!.gen },
        { copyId: idOf(keys[1]!), storageKey: null, revision: stored(keys[1]!)!.gen },
        { copyId: null, storageKey: null, revision: 0 },
        { copyId: null, storageKey: null, revision: 0 },
      ];
      const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);

      expect({
        fields,
        targets: targets.map(({ copyId, storageKey, revision }) => ({ copyId, storageKey, revision })),
        touched,
        commit: commit.aborted,
      }).toEqual({
        fields: expected,
        targets: expected.slice(0, 3),
        touched: { ops: [], reads: [] },
        commit: null,
      });
    });
  });

  describe("commitDiscard", () => {
    test("removes the target's proved key and a superseded key it left to remove, fences only it, and leaves another tab's copy, another page's copy of its file and a not-chosen copy", async () => {
      const p = await load();
      seat(p, { content: "one" }, { id: "t2", path: OTHER, content: "second" });
      p.copies.storeCopyNow(life(p));
      const early = keyHolding("one");
      removeFault = (k) => k === early;
      await settle(p);
      vi.advanceTimersByTime(500);
      await settle(p);
      removeFault = null;
      const late = keysOf().find((k) => form(k) === "protected")!;
      const sibling = keyHolding("second", OTHER);
      const siblingBytes = localStorage.getItem(sibling);
      const left = keysOf();
      const foreign = plantText({ path: PATH, id: "page-b", keyGen: 1, text: "another page's text" });
      const notChosen = plantText({ path: PATH, id: "page-c", keyGen: 1, text: "the text not chosen", kind: "not-chosen" });
      freezeFor(p);
      const mark = ops.length;
      const commit = discard(p);

      expect({
        left: [...left].sort(),
        commit,
        removed: removedSince(mark),
        written: writesSince(mark),
        keys: keysOf(),
        sibling: localStorage.getItem(sibling) === siblingBytes,
        fenced: [p.copies.isWriteFenced(life(p)), p.copies.isWriteFenced(life(p, "t2"))],
        status: { needed: status(p).needed, stored: status(p).stored },
      }).toEqual({
        left: [early, late].sort(),
        commit: { aborted: null, results: [{ tabLifetimeId: life(p), status: "success" }] },
        removed: [early, late].sort(),
        written: [],
        keys: [foreign, notChosen].sort(),
        sibling: true,
        fenced: [true, false],
        status: { needed: true, stored: false },
      });
    });

    test("removes the key of the last text storage kept when a later write of the tab was refused", async () => {
      const { p, key } = await proved();
      writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
      type(p, "typed, then refused");
      const refused = p.copies.storeCopyNow(life(p));
      writeFault = null;
      freezeFor(p);
      const mark = ops.length;
      const commit = discard(p);

      expect({
        refused: { stored: refused.stored, failure: refused.failure },
        commit,
        removed: removedSince(mark),
        keys: keysOf(),
      }).toEqual({
        refused: { stored: false, failure: "quota" },
        commit: { aborted: null, results: [{ tabLifetimeId: life(p), status: "success" }] },
        removed: [key],
        keys: [],
      });
    });

    test("removes a doubt key its lifetime still names in preds, and leaves a lost id's key it names to that id's holder", async () => {
      const { p, key: lost } = await proved();
      const lostBytes = localStorage.getItem(lost);
      pagehide(p, true);
      manager.releaseAll("a");
      holdName(manager, "w", `chan:copy:${idOf(lost)}`);
      pageshow(p, true);
      await settle(p);
      pagehide(p, true);
      type(p, "typed while in doubt");
      freeze(p);
      const doubtKey = keyHolding("typed while in doubt");
      removeFault = (k) => k === doubtKey;
      pageshow(p, true);
      await settle(p);
      removeFault = null;
      const current = keysOf().find((k) => k !== lost && k !== doubtKey)!;
      const names = predKeys(current).map((x) => x.key).sort();
      freezeFor(p);
      const mark = ops.length;
      const commit = discard(p);

      expect({
        names,
        commit: commit.results.map((r) => r.status),
        removed: removedSince(mark),
        lost: localStorage.getItem(lost) === lostBytes,
        holder: manager.holder(`chan:copy:${idOf(lost)}`),
        keys: keysOf(),
      }).toEqual({
        names: [doubtKey, lost].sort(),
        commit: ["success"],
        removed: [current, doubtKey].sort(),
        lost: true,
        holder: "w",
        keys: [lost],
      });
    });

    test.each([
      ["whose tab closed since the targets were read", (p: Page, targets: VerifiedTarget[]): VerifiedTarget[] => {
        p.harness.resetLayout([tab(p)]);
        p.flush();
        return targets;
      }],
      ["that was never open on the page", (_p: Page, targets: VerifiedTarget[]): VerifiedTarget[] => [
        targets[0]!,
        { tabId: "t9", tabLifetimeId: "never-open", localEditRevision: 0, copyId: null, storageKey: null, revision: 0 },
      ]],
    ])("a second target %s makes the commit stale: the first target's keys stay, and nothing is fenced", async (_name, change) => {
      const { p, keys } = await provedTabs("first", "second");
      const bytes = localStorage.getItem(keys[0]!);
      freezeFor(p);
      const targets = change(p, targetsOf(p, ["t1", "t2"]));
      const mark = ops.length;
      const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);

      expect({
        commit,
        touched: ops.slice(mark),
        first: localStorage.getItem(keys[0]!) === bytes,
        fenced: targets.map((t) => p.copies.isWriteFenced(t.tabLifetimeId)),
      }).toEqual({ commit: { aborted: "stale", results: [] }, touched: [], first: true, fenced: [false, false] });
    });

    test.each([
      ["read for another operation", (p: Page): VerifiedTarget[] => targetsOf(p, ["t1", "t2"], "op-0")],
      ["of which a later read for the same operation dropped one", (p: Page): VerifiedTarget[] => {
        const targets = targetsOf(p, ["t1", "t2"]);
        targetsOf(p, ["t2"]);
        return targets;
      }],
    ])("targets %s make the commit stale: every key stays, and nothing is fenced", async (_name, read) => {
      const { p, keys } = await provedTabs("first", "second");
      const bytes = keys.map((k) => localStorage.getItem(k));
      freezeFor(p);
      const targets = read(p);
      const mark = ops.length;
      const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);

      expect({
        commit,
        touched: ops.slice(mark),
        kept: keys.map((k, i) => localStorage.getItem(k) === bytes[i]),
        fenced: ["t1", "t2"].map((id) => p.copies.isWriteFenced(life(p, id))),
      }).toEqual({ commit: { aborted: "stale", results: [] }, touched: [], kept: [true, true], fenced: [false, false] });
    });

    test.each([
      ["in the target", (p: Page) => type(p, "typed after the read"), (p: Page) => p.copies.documentEditRevision()],
      ["in another tab", (p: Page) => type(p, "typed after the read", "t2"), null],
    ])("a person's edit %s since the targets were read makes the commit stale, touching nothing", async (_name, edit, expected) => {
      const { p, keys } = await provedTabs("first", "second");
      const bytes = localStorage.getItem(keys[0]!);
      freezeFor(p);
      const before = p.copies.documentEditRevision();
      const targets = targetsOf(p);
      edit(p);
      const mark = ops.length;
      const commit = p.copies.commitDiscard(OP, DOC, expected ? expected(p) : before, targets);

      expect({ commit, touched: ops.slice(mark), kept: localStorage.getItem(keys[0]!) === bytes, fenced: p.copies.isWriteFenced(life(p)) }).toEqual({
        commit: { aborted: "stale", results: [] }, touched: [], kept: true, fenced: false,
      });
    });

    test.each([
      ["", false],
      [", before a person's edit since the targets were read makes it stale", true],
    ])("a doubt armed at the commit refuses it as in-doubt%s, fencing and removing nothing", async (_name, edited) => {
      const { p, key } = await proved();
      const bytes = localStorage.getItem(key);
      freezeFor(p);
      const expected = p.copies.documentEditRevision();
      const targets = targetsOf(p);
      pagehide(p, true);
      if (edited) type(p, "typed while in doubt");
      const mark = ops.length;
      const commit = p.copies.commitDiscard(OP, DOC, expected, targets);

      expect({ armed: p.copies.doubtArmed(), commit, touched: ops.slice(mark), kept: localStorage.getItem(key) === bytes, fenced: p.copies.isWriteFenced(life(p)) }).toEqual({
        armed: true, commit: { aborted: "in-doubt", results: [] }, touched: [], kept: true, fenced: false,
      });
    });

    test.each([
      ["no close controller is registered", (_p: Page) => {}],
      ["the controller says the page is not frozen", (p: Page) => {
        freezeFor(p).frozen = null;
      }],
      ["the page is frozen for another operation", (p: Page) => void freezeFor(p, "op-2")],
      ["the page is frozen for another document", (p: Page) => void freezeFor(p, OP, "doc-2")],
      ["the page is frozen for another operation while a doubt is armed", (p: Page) => {
        freezeFor(p, "op-2");
        pagehide(p, true);
      }],
    ])("a commit is refused as not-frozen, touching nothing, when %s", async (_name, setup) => {
      const { p, key } = await proved();
      const bytes = localStorage.getItem(key);
      setup(p);
      const mark = ops.length;
      const commit = discard(p);

      expect({ commit, touched: ops.slice(mark), kept: localStorage.getItem(key) === bytes, fenced: p.copies.isWriteFenced(life(p)) }).toEqual({
        commit: { aborted: "not-frozen", results: [] }, touched: [], kept: true, fenced: false,
      });
    });

    test.each([
      ["throws", (): boolean => {
        throw new DOMException("the removal failed", "UnknownError");
      }],
      ["leaves in place without an error", (): boolean => true],
    ])("a removal of the second target's key that storage %s lifts every fence, removes nothing past it, and stores every copy again", async (_name, refuse) => {
      const { p, keys } = await provedTabs("first", "second", "third");
      const bytes = keys.map((k) => localStorage.getItem(k));
      freezeFor(p);
      removeFault = (k) => (k === keys[1] ? refuse() : false);
      const commit = discard(p, ["t1", "t2", "t3"]);
      removeFault = null;

      expect({
        commit,
        fenced: ["t1", "t2", "t3"].map((id) => p.copies.isWriteFenced(life(p, id))),
        stored: ["t1", "t2", "t3"].map((id) => status(p, id).stored),
        first: stored(keys[0]!)?.text,
        untouched: [1, 2].map((i) => localStorage.getItem(keys[i]!) === bytes[i]),
      }).toEqual({
        commit: {
          aborted: null,
          results: [
            { tabLifetimeId: life(p, "t1"), status: "success" },
            { tabLifetimeId: life(p, "t2"), status: "failure", error: "not-removed" },
            { tabLifetimeId: life(p, "t3"), status: "failure", error: "not-attempted" },
          ],
        },
        fenced: [false, false, false],
        stored: [true, true, true],
        first: "first",
        untouched: [true, true],
      });
    });

    test("a generation moved by sync since the targets were read is no change: the commit removes the key the tab writes now", async () => {
      const { p, key } = await proved();
      freezeFor(p);
      const expected = p.copies.documentEditRevision();
      const targets = targetsOf(p);
      p.tabs.setTabContent(tab(p), "synced from another window");
      p.flush();
      p.copies.storeCopyNow(life(p));
      const moved = { gen: (stored(key)!.gen as number) > targets[0]!.revision, text: stored(key)?.text };
      const commit = p.copies.commitDiscard(OP, DOC, expected, targets);

      expect({ moved, commit: commit.results.map((r) => r.status), keys: keysOf() }).toEqual({
        moved: { gen: true, text: "synced from another window" }, commit: ["success"], keys: [],
      });
    });

    test("a copy id rotated by a wake check since the targets were read is no change: the new id's key goes and the lost id's key stays with its holder", async () => {
      const { p, key: lost } = await proved();
      const lostBytes = localStorage.getItem(lost);
      freezeFor(p);
      const targets = targetsOf(p);
      pagehide(p, true);
      manager.releaseAll("a");
      holdName(manager, "w", `chan:copy:${idOf(lost)}`);
      pageshow(p, true);
      await settle(p);
      const rotated = keysOf().find((k) => k !== lost)!;
      const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);

      expect({
        read: { copyId: targets[0]!.copyId, storageKey: targets[0]!.storageKey },
        rotated: idOf(rotated) !== idOf(lost),
        commit: commit.results.map((r) => r.status),
        keys: keysOf(),
        lost: localStorage.getItem(lost) === lostBytes,
      }).toEqual({ read: { copyId: idOf(lost), storageKey: lost }, rotated: true, commit: ["success"], keys: [lost], lost: true });
    });
  });

  describe("the fence", () => {
    test.each([
      ["a wake check that finds the id lost", async (p: Page, key: string) => {
        pagehide(p, true);
        manager.releaseAll("a");
        holdName(manager, "w", `chan:copy:${idOf(key)}`);
        pageshow(p, true);
      }],
      ["the browser taking the hold back", async (p: Page) => {
        pagehide(p, true);
        manager.evict("a");
        pageshow(p, true);
      }],
      ["the lock manager failing", async (p: Page) => {
        vi.spyOn(console, "warn").mockImplementation(() => {});
        p.faults.request = "throw";
        focus(p);
      }],
      ["a doubt's fresh id", async (p: Page) => {
        pagehide(p, true);
        p.tabs.setTabContent(tab(p), "synced while in doubt");
        p.flush();
        freeze(p);
      }],
    ])("a copy id rotated under the fence by %s writes nothing, and the fence stays until its operation lifts it", async (_name, rotate) => {
      const { p, key } = await discarded();
      const mark = ops.length;
      await rotate(p, key);
      await settle(p);
      vi.advanceTimersByTime(500);
      await settle(p);
      const under = { writes: writesSince(mark), fenced: p.copies.isWriteFenced(life(p)), needed: status(p).needed };
      p.copies.clearDiscardFences(OP, [life(p)]);
      p.copies.storeAllCopiesNow();
      const after = keysOf().filter((k) => k !== key);

      expect({ under, after: after.map((k) => idOf(k) !== idOf(key)) }).toEqual({
        under: { writes: [], fenced: true, needed: true },
        after: [true],
      });
    });

    test("a tab reopened under the same id is a new lifetime: unfenced, it keeps its own copy, and the old target neither discards it nor lifts onto it", async () => {
      const { p, targets } = await discarded();
      const old = life(p);
      p.harness.resetLayout([]);
      p.flush();
      p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: "reopened text", saved: SAVED })]);
      await settle(p);
      vi.advanceTimersByTime(500);
      await settle(p);
      const reopened = keysOf();
      const before = {
        fresh: life(p) !== old,
        oldFenced: p.copies.isWriteFenced(old),
        freshFenced: p.copies.isWriteFenced(life(p)),
        stored: status(p).stored,
        texts: reopened.map((k) => stored(k)?.text),
      };
      const bytes = reopened.map((k) => localStorage.getItem(k));
      const late = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);
      p.copies.clearDiscardFences(OP, [old]);
      p.copies.storeAllCopiesNow();

      expect({ before, late, kept: reopened.map((k) => localStorage.getItem(k)), keys: keysOf(), stored: status(p).stored }).toEqual({
        before: { fresh: true, oldFenced: true, freshFenced: false, stored: true, texts: ["reopened text"] },
        late: { aborted: "stale", results: [] },
        kept: bytes,
        keys: reopened,
        stored: true,
      });
    });

    // Each writer meets a lifetime whose copy a close discarded: no key and
    // no proof, while its text still needs a copy, so any writer that runs
    // writes one. The same writer after the discard's operation lifted the
    // fence is the matched case: it writes, so a fenced case that writes
    // nothing writes nothing because of the fence. `armed` is whether the
    // first write of the lifted case comes while the doubt is armed.
    const writers: Array<[string, (p: Page, key: string) => void, boolean]> = [
      ["the debounce", (p) => {
        p.tabs.setTabContent(tab(p), "synced after the discard");
        p.flush();
        vi.advanceTimersByTime(500);
      }, false],
      ["the debounce after a hub's creation, reseed and retire", (p) => {
        localStorage.setItem("chan.replica", "1");
        p.tabDocs.configureTabDocs({
          liveTab: (tabId) => p.tabs.liveFileTabById(tabId) ?? undefined,
          setContent: p.tabs.setTabContent,
          setCaret: p.tabs.setTabCaret,
        });
        const created = p.tabDocs.installTabDoc(tab(p), {
          path: PATH, content: "loaded into a hub\n", mtime: 1, authority_version: 3, authority_epoch: "e1", max_editable_bytes: 1_000_000,
        } as FileResponse);
        const reseeded = p.tabDocs.reinstallTabDoc(tab(p), "reseeded into the hub\n", 1_000_000);
        p.tabDocs.retireTabDoc("t1");
        p.flush();
        expect({ created, reseeded, retired: p.tabDocs.hubFor("t1") === undefined, text: tab(p).content }).toEqual({
          created: "created", reseeded: "reseeded", retired: true, text: "reseeded into the hub\n",
        });
        vi.advanceTimersByTime(500);
      }, false],
      ["a hide", (p) => hide(p), false],
      ["a pagehide that may keep the page", (p) => pagehide(p, true), false],
      ["a freeze", (p) => freeze(p), false],
      ["a pagehide that ends the page", (p) => pagehide(p, false), false],
      ["beforeunload", (p) => beforeunload(p), false],
      ["the flush before a deliberate leave", (p) => p.copies.flushEditsBeforeLeave(), false],
      ["the flush a window_discarded or window_hidden push runs", (p) => void p.copies.flushEditsToRecovery(), false],
      ["storeCopyNow", (p) => void p.copies.storeCopyNow(life(p)), false],
      ["a settle point's store", (p) => void p.copies.storeCopyNowForTab("t1"), false],
      ["storeAllCopiesNow", (p) => void p.copies.storeAllCopiesNow(), false],
      ["a store in the doubt form", (p) => {
        pageshow(p, true);
        p.copies.storeCopyNow(life(p));
      }, true],
      ["the doubt's end", (p) => pageshow(p, true), false],
      ["a wake with input left unread", (p) => {
        p.copies.noteInputHold("t1", true);
        pageshow(p, false);
      }, false],
      ["a wake check that finds the copy id lost", (p, key) => {
        manager.releaseAll("a");
        holdName(manager, "w", `chan:copy:${idOf(key)}`);
        pageshow(p, true);
      }, false],
      ["the browser taking the copy id's hold back", () => manager.evict("a"), false],
      ["the lock manager failing", (p) => {
        vi.spyOn(console, "warn").mockImplementation(() => {});
        p.faults.request = "throw";
        focus(p);
      }, false],
    ];

    test.each(
      writers.flatMap(([name, writer, armed]) => [
        [`${name} writes no copy of a fenced lifetime`, writer, true, armed] as const,
        [`${name} writes the copy once the discard's operation lifts the fence`, writer, false, armed] as const,
      ]),
    )("%s", async (_name, writer, fenced, armed) => {
      const { p, key } = await discarded();
      if (!fenced) p.copies.clearDiscardFences(OP, [life(p)]);
      watched = p;
      const mark = ops.length;
      writer(p, key);
      await settle(p);
      const writes = writesSince(mark);

      if (fenced) {
        expect({ writes, removed: removedSince(mark), keys: keysOf(), fenced: p.copies.isWriteFenced(life(p)) }).toEqual({
          writes: [], removed: [], keys: [], fenced: true,
        });
      } else {
        expect({
          wrote: writes.some((o) => o.value?.text === tab(p).content),
          armed: writes[0]?.armed,
          fenced: p.copies.isWriteFenced(life(p)),
        }).toEqual({ wrote: true, armed, fenced: false });
      }
    });

    test("storeCopyNow on a fenced lifetime answers its status as it stands: needed, not stored, and no failure", async () => {
      const { p } = await discarded();

      expect(p.copies.storeCopyNow(life(p))).toEqual({
        needed: true, stored: false, proved: false, pending: false, form: null, failure: null, suspended: false, stranded: false,
      });
    });

    test.each([
      ["writes nothing while the lifetime is fenced", true],
      ["writes the copy under its protected key once the discard's operation lifts the fence", false],
    ])("the grant of a copy id that arrives after the discard %s", async (_name, fenced) => {
      const p = await load();
      seat(p, { content: "unsaved one" });
      p.copies.storeCopyNow(life(p));
      const early = keyHolding("unsaved one");
      freezeFor(p);
      const commit = discard(p);
      if (!fenced) p.copies.clearDiscardFences(OP, [life(p)]);
      const mark = ops.length;
      await settle(p);

      expect({
        commit: commit.results.map((r) => r.status),
        granted: manager.holder(`chan:copy:${idOf(early)}`),
        writes: writesSince(mark).map((o) => ({ form: form(o.key), text: o.value?.text })),
        fenced: p.copies.isWriteFenced(life(p)),
      }).toEqual({
        commit: ["success"],
        granted: "a",
        writes: fenced ? [] : [{ form: "protected", text: "unsaved one" }],
        fenced,
      });
    });

    // A fenced lifetime holds no key and no proof, and these paths act only
    // on a proof or an owned key, so they find nothing of it to rewrite or
    // remove.
    test.each([
      ["a storage event naming its discarded key", (p: Page, key: string, value: string) => storageEvent(p, key, value, null)],
      ["a storage event clearing the store", (p: Page) => storageEvent(p, null, null, null)],
      ["the pending-cleanup retry at the tab's close", (p: Page) => {
        p.harness.resetLayout([]);
        p.flush();
      }],
    ])("%s writes and removes nothing of a fenced lifetime", async (_name, event) => {
      const { p, key, value } = await discarded();
      const lifetime = life(p);
      const mark = ops.length;
      event(p, key, value);
      await settle(p);
      vi.advanceTimersByTime(500);
      await settle(p);

      expect({ writes: writesSince(mark), removed: removedSince(mark), keys: keysOf(), fenced: p.copies.isWriteFenced(lifetime) }).toEqual({
        writes: [], removed: [], keys: [], fenced: true,
      });
    });

    // A commit fences every target and only then removes, in one call no
    // shipped store calls back into, so nothing in a browser runs between the
    // two. A store whose removal runs a writer shows the order: while the
    // second target's key goes, the first target's key is already gone, the
    // third still holds its key and its proof, and a writer that met either
    // unfenced would store it again.
    test.each([
      ["a store of every copy", (p: Page) => void p.copies.storeAllCopiesNow()],
      ["a store of the target whose key just went", (p: Page) => void p.copies.storeCopyNow(life(p, "t1"))],
      ["a storage event naming the key of a target still waiting its turn", (p: Page, keys: string[], bytes: Array<string | null>) =>
        storageEvent(p, keys[2]!, bytes[2]!, null)],
      ["a storage event clearing the store", (p: Page) => storageEvent(p, null, null, null)],
    ])("%s, run from inside a discard's removal, writes nothing: every target is fenced before the first key goes", async (_name, writer) => {
      const { p, keys } = await provedTabs("first", "second", "third");
      const bytes = keys.map((k) => localStorage.getItem(k));
      freezeFor(p);
      const targets = targetsOf(p, ["t1", "t2", "t3"]);
      const mark = ops.length;
      const during: Array<{ gone: boolean[]; fenced: boolean[] }> = [];
      removeFault = (k) => {
        if (k !== keys[1] || during.length > 0) return false;
        during.push({
          gone: keys.map((key) => localStorage.getItem(key) === null),
          fenced: ["t1", "t2", "t3"].map((id) => p.copies.isWriteFenced(life(p, id))),
        });
        writer(p, keys, bytes);
        return false;
      };
      const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);
      removeFault = null;

      expect({ during, commit: commit.results.map((r) => r.status), writes: writesSince(mark), keys: recoveryKeys() }).toEqual({
        during: [{ gone: [true, false, false], fenced: [true, true, true] }],
        commit: ["success", "success", "success"],
        writes: [],
        keys: [],
      });
    });

    test("a store of every copy run from inside a removal the store then refuses writes nothing either, and the copies are stored again only once the fences lift", async () => {
      const { p, keys } = await provedTabs("first", "second");
      freezeFor(p);
      const targets = targetsOf(p, ["t1", "t2"]);
      const mark = ops.length;
      let inside: Op[] | null = null;
      removeFault = (k) => {
        if (k !== keys[1]) return false;
        if (inside === null) {
          p.copies.storeAllCopiesNow();
          inside = writesSince(mark);
        }
        return true;
      };
      const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), targets);
      removeFault = null;

      expect({
        inside,
        commit: commit.results.map((r) => r.status),
        after: writesSince(mark).map((o) => o.value?.text),
        fenced: ["t1", "t2"].map((id) => p.copies.isWriteFenced(life(p, id))),
        stored: ["t1", "t2"].map((id) => status(p, id).stored),
      }).toEqual({ inside: [], commit: ["success", "failure"], after: ["first"], fenced: [false, false], stored: [true, true] });
    });

    test("a lifetime already discarded names no stored key when read again, and a second commit of it removes and writes nothing", async () => {
      const { p, key, targets } = await discarded();
      const mark = ops.length;
      const again = targetsOf(p);
      const commit = p.copies.commitDiscard(OP, DOC, p.copies.documentEditRevision(), again);

      expect({
        first: targets.map((t) => t.storageKey),
        again: again.map((t) => ({ copyId: t.copyId === targets[0]!.copyId, storageKey: t.storageKey })),
        commit,
        touched: ops.slice(mark),
        proved: status(p).proved,
        fenced: p.copies.isWriteFenced(life(p)),
      }).toEqual({
        first: [key],
        again: [{ copyId: true, storageKey: null }],
        commit: { aborted: null, results: [{ tabLifetimeId: life(p), status: "success" }] },
        touched: [],
        proved: false,
        fenced: true,
      });
    });

    test("clearDiscardFences lifts only the fences its own operation set, and a store then writes the lifted lifetime's copy alone", async () => {
      const { p } = await provedTabs("first", "second");
      const barrier = freezeFor(p);
      discard(p, ["t1"]);
      barrier.frozen = { operationId: "op-2", documentId: DOC };
      discard(p, ["t2"], "op-2");
      p.copies.clearDiscardFences(OP, [life(p, "t1"), life(p, "t2")]);
      const all = p.copies.storeAllCopiesNow();

      expect({
        fenced: [p.copies.isWriteFenced(life(p, "t1")), p.copies.isWriteFenced(life(p, "t2"))],
        all,
        texts: recoveryKeys().map((k) => stored(k)?.text),
      }).toEqual({ fenced: [false, true], all: { allCopiesStored: true, failures: [] }, texts: ["first"] });
    });
  });

  describe("holds and last pushes", () => {
    test.each([
      ["a hide", (p: Page) => hide(p), []],
      ["a pagehide that ends the page", (p: Page) => pagehide(p, false), ["t3"]],
      ["beforeunload", (p: Page) => beforeunload(p), ["t3"]],
    ])("%s holds no fenced tab's editor, and pushes neither a fenced tab nor one the close barrier covers", async (_name, event, pushed) => {
      const { p } = await provedTabs("first", "second", "third");
      const held: string[] = [];
      const sent: string[] = [];
      for (const id of ["t1", "t2", "t3"]) {
        p.tabs.registerPendingEditFlush(id, { send: () => void sent.push(id), hold: () => (held.push(id), false) });
      }
      const barrier = freezeFor(p);
      barrier.covers = (l) => l === life(p, "t2");
      discard(p, ["t1"]);
      event(p);

      expect({ held, sent }).toEqual({ held: ["t2", "t3"], sent: pushed });
    });
  });
});
