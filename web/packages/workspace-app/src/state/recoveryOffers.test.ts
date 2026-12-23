// @vitest-environment jsdom
//
// The offers of copies other page loads left: which copies a tab is offered
// and with what words, how the loading tabs of one path share the claimed
// candidates, what a grant re-reads, what equality removes, what Restore
// refuses and what it removes once it applied, and what Discard removes.
//
// Each page is loaded through `openPage` (fresh module instances over the one
// jsdom localStorage and one FakeLockManager). A copy another load left is
// either written by a real page of its own or planted as that page would
// have written it, with its id's lock held by a window of the fake while
// that writer lives.

import { ChangeSet, EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  copyPath,
  focus,
  freeze,
  holdName,
  openPage,
  pagehide,
  pageshow,
  plantReplica,
  plantText,
  recoveryKeys,
  ROOT,
  settle,
  storageEvent,
  stored,
  type Page,
  type PageOptions,
} from "../__tests__/recoveryHarness";
import type { FileResponse } from "../api/types";
import { classifyStored, copyKey, parseCopyKey } from "./recoveryCodec";
import type { CopyOffer } from "./recoveryOffers.svelte";
import { applyLocalTransaction, loadReplica, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const OTHER = "notes/other.md";
const SAVED = "line one\nline two\n";

let manager: FakeLockManager;

interface Op {
  op: "set" | "remove";
  key: string;
  holder: string | null;
}

let ops: Op[] = [];
let writeFault: ((key: string) => unknown) | null = null;
let removeFault: ((key: string) => unknown) | null = null;
let readFault: ((key: string) => unknown) | null = null;

function holderOf(key: string): string | null {
  const parts = parseCopyKey(key);
  return parts ? manager.holder(`chan:copy:${parts.id}`) : null;
}

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  ops = [];
  writeFault = null;
  removeFault = null;
  readFault = null;
  const realSet = Storage.prototype.setItem;
  const realRemove = Storage.prototype.removeItem;
  const realGet = Storage.prototype.getItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    const fault = writeFault?.(key);
    if (fault !== undefined) throw fault;
    if (key.startsWith("chan:recovery:")) ops.push({ op: "set", key, holder: holderOf(key) });
    realSet.call(this, key, value);
  });
  vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, key: string) {
    const fault = removeFault?.(key);
    if (fault !== undefined) throw fault;
    if (key.startsWith("chan:recovery:")) ops.push({ op: "remove", key, holder: holderOf(key) });
    realRemove.call(this, key);
  });
  vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, key: string) {
    const fault = readFault?.(key);
    if (fault !== undefined) throw fault;
    return realGet.call(this, key);
  });
});

afterEach(() => {
  writeFault = null;
  removeFault = null;
  readFault = null;
  closePages();
  vi.unstubAllGlobals();
  document.body.innerHTML = "";
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

function load(id = "b", options: PageOptions = {}): Promise<Page> {
  return openPage(manager, id, options);
}

/// Seats file tabs on PATH (ids t1, t2, ...), loaded over SAVED and clean
/// unless told otherwise, in the page's one pane.
async function seat(p: Page, ...tabs: Array<Partial<FileTab>>): Promise<void> {
  if (tabs.length === 0) tabs = [{}];
  p.harness.resetLayout(
    tabs.map((t, i) => p.harness.fileTab({ id: `t${i + 1}`, path: PATH, content: SAVED, saved: SAVED, ...t })),
  );
  await settle(p);
}

/// Adds a loaded tab of PATH to the page's pane, after the ones it holds.
async function arrive(p: Page, id: string, t: Partial<FileTab> = {}): Promise<void> {
  const pane = p.tabs.layout.nodes[p.tabs.layout.rootId] as { tabs: FileTab[] };
  pane.tabs.push(p.harness.fileTab({ id, path: PATH, content: SAVED, saved: SAVED, ...t }));
  await settle(p);
}

function tab(p: Page, id = "t1"): FileTab {
  const t = p.harness.readTab(id);
  if (!t) throw new Error(`no tab ${id}`);
  return t;
}

function life(p: Page, id = "t1"): string {
  return tab(p, id).tabLifetimeId;
}

function offers(p: Page, id = "t1"): readonly CopyOffer[] {
  return p.offers.copyOffers(life(p, id));
}

/// What a tab's offers say, first to last.
function shown(p: Page, id = "t1") {
  return offers(p, id).map((o) => ({ key: o.key, source: o.source, text: o.text, writer: o.writer }));
}

function type(p: Page, text: string, id = "t1"): void {
  p.tabs.setTabContentByPerson(tab(p, id), text);
  p.flush();
}

/// The person's Restore of `offer`, applying its text as the tab does for a
/// tab with no board.
function restore(p: Page, offer: CopyOffer, id = "t1") {
  return p.offers.restoreCopyOffer(life(p, id), offer, () => p.tabs.setTabContentByPerson(tab(p, id), offer.text) === "applied");
}

function name(id: string): string {
  return `chan:copy:${id}`;
}

/// How many lock requests the page made for `id`'s name.
function asks(p: Page, id: string): number {
  return p.locks.requests.filter((r) => r.name === name(id)).length;
}

/// Stores a format-2 value under PATH's protected key of `id` whose kind
/// this version does not know, with `text` when given.
function plantUnchecked(id: string, text: string | null, writtenAt = Date.now()): string {
  const key = copyKey(copyPath(PATH), id, null);
  localStorage.setItem(key, JSON.stringify({
    format: 2, kind: "future", root: "/w", draft: false, part: PATH, id, history: `h-${id}`, gen: 1, preds: [],
    writtenAt, lock: true, lineage: [], unverifiedLost: [], ...(text === null ? {} : { text }),
  }));
  return key;
}

/// Stores a format-2 value under PATH's unprotected key of `id` whose kind
/// this version does not know: offered behind the confirmation.
function plantLooseUnchecked(id: string, text: string): string {
  const key = copyKey(copyPath(PATH), id, 1);
  localStorage.setItem(key, JSON.stringify({
    format: 2, kind: "future", root: "/w", draft: false, part: PATH, id, history: `h-${id}`, gen: 1, preds: [],
    writtenAt: Date.now(), lock: false, lineage: [], unverifiedLost: [], text,
  }));
  return key;
}

/// A replica copy under the allocator `id` whose queue holds an insert and
/// its undo: its text is `text`, yet it holds two updates to send.
function queuedCopy(id: string, text: string): ReplicaCopy {
  let r = loadReplica(
    { workspaceWindow: true, draft: false, editableText: true, content: text, authorityEpoch: "e1", authorityVersion: 3, mtimeNs: null, maxEditableBytes: 1_000_000 },
    id,
  );
  r = applyLocalTransaction(r, ChangeSet.of({ from: 0, insert: "X" }, text.length)).replica;
  r = applyLocalTransaction(r, ChangeSet.of({ from: 0, to: 1 }, text.length + 1)).replica;
  return serializeForRecovery(r);
}

/// A replica copy under the allocator `id` with nothing queued, asked or
/// pending over a known base: its text is `text`.
function settledCopy(id: string, text: string): ReplicaCopy {
  return serializeForRecovery(loadReplica(
    { workspaceWindow: true, draft: false, editableText: true, content: text, authorityEpoch: "e1", authorityVersion: 3, mtimeNs: null, maxEditableBytes: 1_000_000 },
    id,
  ));
}

/// A dirty tab in the window `w`, its copy written under its protected key
/// while `w` lives.
async function writer(text = "theirs"): Promise<{ w: Page; key: string }> {
  const w = await load("w");
  await seat(w, { content: text });
  w.copies.storeCopyNow(life(w));
  const key = recoveryKeys().find((k) => stored(k)?.text === text && parseCopyKey(k)?.gen === null);
  if (!key) throw new Error("the writer wrote no protected copy");
  return { w, key };
}

// ---------------------------------------------------------------------------

describe("what is offered", () => {
  test("a live writer's protected copy is not offered; once its window dies it is offered with its writer gone", async () => {
    const { key } = await writer();
    const b = await load();
    await seat(b);
    const whileAlive = { offers: shown(b), waiting: manager.waiting(name(parseCopyKey(key)!.id)) };
    manager.kill("w");
    await settle(b);

    expect({ whileAlive, after: shown(b), lineage: offers(b)[0]?.lineage }).toEqual({
      whileAlive: { offers: [], waiting: 1 },
      after: [{ key, source: "claim", text: "theirs", writer: "gone" }],
      lineage: [],
    });
  });

  test("a lock: false copy is offered with its writer unknown and never claimed", async () => {
    const key = plantText({ path: PATH, id: "loose", keyGen: 2, text: "loose text" });
    const b = await load();
    await seat(b);

    expect({ offers: shown(b), asked: b.locks.requests.filter((r) => r.name === name("loose")).length, holder: manager.holder(name("loose")) }).toEqual({
      offers: [{ key, source: "loose", text: "loose text", writer: "unknown" }], asked: 0, holder: null,
    });
  });

  test.each([
    ["named in another copy's preds at its generation", () => {
      const old = plantText({ path: PATH, id: "older", keyGen: 1, history: "h1", text: "superseded" });
      plantText({ path: PATH, id: "newer", keyGen: 1, history: "h2", preds: [{ key: old, gen: 1 }], text: "current", writtenAt: Date.now() - 5_000 });
    }],
    ["a lower generation of its history", () => {
      plantText({ path: PATH, id: "first", keyGen: 1, history: "h", text: "superseded" });
      plantText({ path: PATH, id: "second", keyGen: 2, history: "h", text: "current", writtenAt: Date.now() - 5_000 });
    }],
    ["a protected copy a later generation of its history replaced", () => {
      plantText({ path: PATH, id: "first", keyGen: null, history: "h", gen: 1, text: "superseded" });
      plantText({ path: PATH, id: "second", keyGen: 2, history: "h", text: "current", writtenAt: Date.now() - 5_000 });
    }],
  ])("a key %s is never offered or claimed", async (_name, plant) => {
    plant();
    const b = await load();
    await seat(b);

    expect({ texts: shown(b).map((o) => o.text), claimed: b.locks.requests.filter((r) => r.name === name("first") || r.name === name("older")).length }).toEqual({
      texts: ["current"], claimed: 0,
    });
  });

  test("a key named in preds at another generation is not superseded by that name", async () => {
    const old = plantText({ path: PATH, id: "older", keyGen: 1, history: "h1", text: "still current" });
    plantText({ path: PATH, id: "newer", keyGen: 1, history: "h2", preds: [{ key: old, gen: 5 }], text: "current", writtenAt: Date.now() - 5_000 });
    const b = await load();
    await seat(b);

    expect(shown(b).map((o) => o.text).sort()).toEqual(["current", "still current"]);
  });

  // A copy id counts as this page's own only while the lifetime that holds it lives: a closed tab's copy is the next tab's to recover, in this page too.
  test("this page's own copies are never offered while their tab lives, a sibling's and a doubt copy; a closed tab's copy is offered to the next tab of its path", async () => {
    const b = await load();
    await seat(b, { content: "mine" }, { id: "t2" });
    b.copies.storeCopyNow(life(b));
    pagehide(b, true);
    type(b, "mine in doubt");
    freeze(b);
    await arrive(b, "t3");
    const inDoubt = { t2: shown(b, "t2"), t3: shown(b, "t3"), keys: recoveryKeys().length };
    pageshow(b, true);
    await settle(b);
    const awake = { t2: shown(b, "t2"), t3: shown(b, "t3"), keys: recoveryKeys() };
    // The dirty tab closes; its copy stays in storage.
    const pane = b.tabs.layout.nodes[b.tabs.layout.rootId] as { tabs: FileTab[] };
    pane.tabs.splice(0, 1);
    await settle(b);
    await arrive(b, "t4");
    const closedKey = awake.keys.length === 1 ? awake.keys[0] : null;

    expect({
      inDoubt,
      awake: { t2: awake.t2, t3: awake.t3, keys: awake.keys.length },
      afterClose: { t2: shown(b, "t2"), t4: shown(b, "t4"), keys: recoveryKeys() },
    }).toEqual({
      inDoubt: { t2: [], t3: [], keys: 2 },
      awake: { t2: [], t3: [], keys: 1 },
      afterClose: { t2: [{ key: closedKey, source: "claim", text: "mine in doubt", writer: "gone" }], t4: [], keys: [closedKey] },
    });
  });

  test("claimed offers come first, then unprotected copies, then a copy this version cannot check", async () => {
    const now = Date.now();
    const unchecked = copyKey(copyPath(PATH), "u", 1);
    localStorage.setItem(unchecked, JSON.stringify({
      format: 2, kind: "future", root: "/w", draft: false, part: PATH, id: "u", history: "hu", gen: 1, preds: [],
      writtenAt: now, lock: false, lineage: [], unverifiedLost: [], text: "unchecked",
    }));
    plantText({ path: PATH, id: "loose", keyGen: 1, text: "loose", writtenAt: now - 1_000 });
    plantText({ path: PATH, id: "claimed", keyGen: null, text: "claimed", writtenAt: now - 2_000 });
    const b = await load();
    await seat(b);

    expect(shown(b).map((o) => [o.text, o.source])).toEqual([["claimed", "claim"], ["loose", "loose"], ["unchecked", "unchecked"]]);
  });

  test("a valid copy is offered before a claimed copy this version cannot check, however newer that one is", async () => {
    const now = Date.now();
    plantUnchecked("u", "newer, unchecked", now);
    plantText({ path: PATH, id: "loose", keyGen: 1, text: "loose", writtenAt: now - 1_000 });
    plantText({ path: PATH, id: "claimed", keyGen: null, text: "older, valid", writtenAt: now - 2_000 });
    const b = await load();
    await seat(b);

    expect(shown(b).map((o) => [o.text, o.source])).toEqual([["older, valid", "claim"], ["loose", "loose"], ["newer, unchecked", "unchecked"]]);
  });

  // The order a tab shows is its own candidate, then the extras it holds
  // for its path, however the claims came and went.
  test("a tab's own claimed offer comes before its extra, even when the own claim was made again after the extra's", async () => {
    const now = Date.now();
    plantText({ path: PATH, id: "x2", keyGen: null, text: "newer", writtenAt: now - 1_000 });
    plantText({ path: PATH, id: "x1", keyGen: null, text: "older", writtenAt: now - 2_000 });
    const b = await load();
    await seat(b);
    const first = shown(b).map((o) => o.text);
    // The page loses its locks while asleep, the browser letting them go together, and another window takes x2's name: its claim is made again and waits until that window lets it go.
    pagehide(b, true);
    manager.releaseAll(b.id);
    holdName(manager, "w2", name("x2"));
    pageshow(b, true);
    await settle(b);
    manager.kill("w2");
    await settle(b);

    expect({ first, again: shown(b).map((o) => o.text) }).toEqual({ first: ["newer", "older"], again: ["newer", "older"] });
  });

  test("a tab's own claimed offer comes before an extra written after the load, however newer the extra is", async () => {
    const now = Date.now();
    plantText({ path: PATH, id: "x1", keyGen: null, text: "own, older", writtenAt: now - 2_000 });
    const b = await load();
    await seat(b);
    const first = shown(b).map((o) => o.text);
    const key = plantText({ path: PATH, id: "x2", keyGen: null, text: "extra, newer", writtenAt: now - 1_000 });
    storageEvent(b, key, null, localStorage.getItem(key));
    await settle(b);

    expect({ first, after: shown(b).map((o) => [o.text, o.source]) }).toEqual({
      first: ["own, older"], after: [["own, older", "claim"], ["extra, newer", "claim"]],
    });
  });

  test("a tab loaded before the workspace root arrived is offered its path's copies once the root arrives", async () => {
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load("b", { root: null });
    await seat(b);
    const before = shown(b);
    b.workspace.workspace.info = { root: ROOT, label: "w" } as never;
    await settle(b);

    expect({ before, after: shown(b).map((o) => o.text) }).toEqual({ before: [], after: ["theirs"] });
  });

  test("a copy rewritten in place with only its lineage changed is offered with the new lineage", async () => {
    const key = plantText({ path: PATH, id: "loose", keyGen: 1, text: "theirs" });
    const b = await load();
    await seat(b);
    const before = offers(b)[0]?.lineage;
    plantText({ path: PATH, id: "loose", keyGen: 1, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    storageEvent(b, key, null, localStorage.getItem(key));
    await settle(b);

    expect({ before, after: offers(b)[0]?.lineage }).toEqual({ before: [], after: [{ id: "a", upTo: 1 }] });
  });

  test("an install that follows a teardown offers again a copy the last install answered and could not remove", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load("b", { locks: null });
    await seat(b);
    b.offers.discardCopyOffer(offers(b)[0]!);
    await settle(b);
    const answered = shown(b);
    b.close();
    b.install();
    await seat(b);

    expect({ answered, again: shown(b).map((o) => o.text), kept: stored(key)?.text }).toEqual({ answered: [], again: ["theirs"], kept: "theirs" });
  });

  test("a copy another window writes after the load is offered at its storage event", async () => {
    const b = await load();
    await seat(b);
    const before = shown(b);
    const key = plantText({ path: PATH, id: "late", keyGen: 1, text: "arrived later" });
    storageEvent(b, key, null, localStorage.getItem(key));
    await settle(b);

    expect({ before, after: shown(b).map((o) => o.text) }).toEqual({ before: [], after: ["arrived later"] });
  });

  test("a tab that closes with its offer unanswered lets the claim go and leaves the copy", async () => {
    const key = plantText({ path: PATH, id: "gone", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b, {}, { id: "t2", path: OTHER });
    const held = manager.holder(name("gone"));
    const pane = b.tabs.layout.nodes[b.tabs.layout.rootId] as { tabs: FileTab[] };
    pane.tabs.splice(0, 1);
    await settle(b);

    expect({ held, after: manager.holder(name("gone")), kept: stored(key)?.text }).toEqual({ held: "b", after: null, kept: "theirs" });
  });
});

describe("loading tabs of one path share the candidates", () => {
  /// Three protected copies of PATH whose writers are gone, newest first.
  function three(): string[] {
    const now = Date.now();
    return [
      plantText({ path: PATH, id: "x3", keyGen: null, text: "newest", writtenAt: now - 1_000 }),
      plantText({ path: PATH, id: "x2", keyGen: null, text: "middle", writtenAt: now - 2_000 }),
      plantText({ path: PATH, id: "x1", keyGen: null, text: "oldest", writtenAt: now - 3_000 }),
    ];
  }

  test("tabs loading together each take one candidate, newest first in load order, before any takes a second", async () => {
    three();
    const b = await load();
    await seat(b, {}, { id: "t2" });

    expect({ t1: shown(b, "t1").map((o) => o.text), t2: shown(b, "t2").map((o) => o.text) }).toEqual({
      t1: ["newest", "oldest"], t2: ["middle"],
    });
  });

  // Copies pair with tabs in load order: the tab that loaded first keeps the
  // candidate it took, the one its banner shows, and the tab that arrives
  // takes an extra; reassigning the first tab's own candidate would withdraw
  // the offer the person is reading.
  test("a second tab arriving takes the first tab's extra, not its own candidate", async () => {
    const now = Date.now();
    plantText({ path: PATH, id: "x2", keyGen: null, text: "newer", writtenAt: now - 1_000 });
    plantText({ path: PATH, id: "x1", keyGen: null, text: "older", writtenAt: now - 2_000 });
    const b = await load();
    await seat(b);
    const alone = shown(b).map((o) => o.text);
    await arrive(b, "t2");

    expect({ alone, t1: shown(b, "t1").map((o) => o.text), t2: shown(b, "t2").map((o) => o.text) }).toEqual({
      alone: ["newer", "older"], t1: ["newer"], t2: ["older"],
    });
  });

  test("a third tab arriving takes over the extra held for the first tab's unanswered offer", async () => {
    three();
    const b = await load();
    await seat(b, {}, { id: "t2" });
    await arrive(b, "t3");

    expect({ t1: shown(b, "t1").map((o) => o.text), t2: shown(b, "t2").map((o) => o.text), t3: shown(b, "t3").map((o) => o.text) }).toEqual({
      t1: ["newest"], t2: ["middle"], t3: ["oldest"],
    });
  });

  test("tabs loading together take a valid copy before one this version cannot check, however newer that one is", async () => {
    const now = Date.now();
    plantUnchecked("u", "newer, unchecked", now);
    plantText({ path: PATH, id: "v", keyGen: null, text: "older, valid", writtenAt: now - 2_000 });
    const b = await load();
    await seat(b, {}, { id: "t2" });

    expect({ t1: shown(b, "t1").map((o) => o.text), t2: shown(b, "t2").map((o) => o.text) }).toEqual({
      t1: ["older, valid"], t2: ["newer, unchecked"],
    });
  });

  // A tab that arrives later takes what it would have taken loading with
  // the first: the next newest copy.
  test("a tab arriving later takes the newest of the extras the first tab shows", async () => {
    three();
    const b = await load();
    await seat(b);
    const alone = shown(b).map((o) => o.text);
    await arrive(b, "t2");

    expect({ alone, t1: shown(b, "t1").map((o) => o.text), t2: shown(b, "t2").map((o) => o.text) }).toEqual({
      alone: ["newest", "middle", "oldest"], t1: ["newest", "oldest"], t2: ["middle"],
    });
  });

  test("a tab reloading in place keeps its claim's lock and decides the claim again on the text the reload brings", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "the reloaded text" });
    const b = await load();
    await seat(b);
    const first = shown(b).map((o) => o.text);
    tab(b).loading = true;
    await settle(b);
    const reloading = { offers: shown(b), holder: manager.holder(name("x")) };
    // The reload brings the copy's text: the copy is equal and inert.
    Object.assign(tab(b), { saved: "the reloaded text", content: "the reloaded text", loading: false });
    await settle(b);

    expect({
      first,
      reloading,
      asked: asks(b, "x"),
      removedHolding: ops.filter((o) => o.op === "remove" && o.key === key).map((o) => o.holder),
      holder: manager.holder(name("x")),
      offers: shown(b),
    }).toEqual({ first: ["the reloaded text"], reloading: { offers: [], holder: "b" }, asked: 1, removedHolding: ["b"], holder: null, offers: [] });
  });

  // The offer was decided on the text before the reload; it is decided
  // again only once the doubt ends, and shown by no tab until then.
  test("a reload that ends while a doubt is armed shows no offer decided before it, and decides the claim once the doubt ends", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "the reloaded text" });
    const b = await load();
    await seat(b);
    const first = shown(b).map((o) => o.text);
    tab(b).loading = true;
    await settle(b);
    pagehide(b, true);
    Object.assign(tab(b), { saved: "the reloaded text", content: "the reloaded text", loading: false });
    await settle(b);
    const inDoubt = { armed: b.copies.doubtArmed(), offers: shown(b), holder: manager.holder(name("x")) };
    pageshow(b, true);
    await settle(b);

    expect({ first, inDoubt, gone: localStorage.getItem(key), holder: manager.holder(name("x")), offers: shown(b) }).toEqual({
      first: ["the reloaded text"], inDoubt: { armed: true, offers: [], holder: "b" }, gone: null, holder: null, offers: [],
    });
  });

  // An extra was decided on the first tab's text; the tab that takes it
  // over may already show the copy's own text.
  test("a tab that takes over an extra whose text it loaded removes that inert copy under its lock and is not offered it", async () => {
    const now = Date.now();
    plantText({ path: PATH, id: "x2", keyGen: null, text: "own", writtenAt: now - 1_000 });
    const key = plantText({ path: PATH, id: "x1", keyGen: null, text: "disk now\n", writtenAt: now - 2_000 });
    const b = await load();
    await seat(b);
    const alone = shown(b).map((o) => o.text);
    await arrive(b, "t2", { saved: "disk now\n", content: "disk now\n" });

    expect({
      alone,
      t1: shown(b, "t1").map((o) => o.text),
      t2: shown(b, "t2"),
      gone: localStorage.getItem(key),
      removedHolding: ops.filter((o) => o.op === "remove" && o.key === key).map((o) => o.holder),
      holder: manager.holder(name("x1")),
    }).toEqual({ alone: ["own", "disk now\n"], t1: ["own"], t2: [], gone: null, removedHolding: ["b"], holder: null });
  });
});

describe("under every grant", () => {
  test.each([
    ["replaced", "decided on what storage then holds", (key: string) => {
      plantText({ path: PATH, id: "x", keyGen: null, text: "rewritten before the grant" });
      return key;
    }, ["rewritten before the grant"]],
    ["removed", "offers nothing", (key: string) => {
      localStorage.removeItem(key);
      return key;
    }, []],
  ])("a key %s between the scan and the grant is %s", async (_how, _what, change, texts) => {
    holdName(manager, "w", name("x"));
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "read at the scan" });
    const b = await load();
    await seat(b);
    const before = shown(b);
    change(key);
    manager.kill("w");
    await settle(b);

    expect({ before, after: shown(b).map((o) => o.text), holder: texts.length === 0 ? manager.holder(name("x")) : "b" }).toEqual({
      before: [], after: texts, holder: texts.length === 0 ? null : "b",
    });
  });

  test("a claim whose id comes free while the doubt is armed takes it and decides only once the check ends the doubt", async () => {
    holdName(manager, "w", name("x"));
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    pagehide(b, true);
    manager.kill("w");
    await settle(b);
    const armed = { offers: shown(b), holder: manager.holder(name("x")) };
    pageshow(b, true);
    await settle(b);

    expect({ armed, after: shown(b).map((o) => o.text), holder: manager.holder(name("x")) }).toEqual({
      armed: { offers: [], holder: null }, after: ["theirs"], holder: "b",
    });
  });

  // Nothing read before an arm is acted on after it: a grant whose lifecycle
  // generation went stale either decides afresh after the doubt or lets its lock go; it never keeps the
  // lock with no offer, which would hide the copy and block its other
  // claimants for the page's life.
  test("a claim granted after an arm and its check ends decides afresh or lets its lock go", async () => {
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    let grant!: () => void;
    b.faults.late = { names: (n) => n === name("x"), until: new Promise<void>((resolve) => (grant = resolve)) };
    b.harness.resetLayout([b.harness.fileTab({ id: "t1", path: PATH, content: SAVED, saved: SAVED })]);
    b.flush();
    for (let i = 0; i < 5; i += 1) await Promise.resolve();
    const asked = b.locks.requests.some((r) => r.name === name("x") && r.ifAvailable);
    pagehide(b, true);
    pageshow(b, true);
    await settle(b);
    const checked = !b.copies.doubtArmed();
    grant();
    await settle(b);
    const holder = manager.holder(name("x"));

    expect({ asked, checked, decided: shown(b).length === 1 || holder === null }).toEqual({ asked: true, checked: true, decided: true });
  });

  test("a claimed offer whose lock the page lost while asleep is withdrawn, kept, and offered again once its new holder goes", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    const first = shown(b).map((o) => o.text);
    // The browser lets the sleeping page's locks go together, and another window takes x's name before the wake check.
    pagehide(b, true);
    manager.releaseAll(b.id);
    holdName(manager, "w2", name("x"));
    pageshow(b, true);
    await settle(b);
    const lost = { offers: shown(b), kept: stored(key)?.text };
    manager.kill("w2");
    await settle(b);

    expect({ first, lost, again: shown(b).map((o) => o.text) }).toEqual({
      first: ["theirs"], lost: { offers: [], kept: "theirs" }, again: ["theirs"],
    });
  });

  /// Seats PATH's tab over a protected copy equal to SAVED whose grant runs right after `change`, before the page looked at its tabs again.
  async function grantedAfter(change: (b: Page) => void): Promise<{ b: Page; key: string }> {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: SAVED });
    const b = await load();
    let grant!: () => void;
    const until = new Promise<void>((resolve) => (grant = resolve));
    // Registered before the page's held-back grant, so it runs just before.
    void until.then(() => change(b));
    b.faults.late = { names: (n) => n === name("x"), until };
    await seat(b);
    grant();
    await settle(b);
    return { b, key };
  }

  // The claim is let go, and its copy is not compared with the text of a file it was not claimed for.
  test("a claim granted as its tab moved to another path is let go, not decided", async () => {
    const { b, key } = await grantedAfter((p) => void (tab(p).path = OTHER));

    expect({ kept: stored(key)?.text, holder: manager.holder(name("x")), offers: shown(b) }).toEqual({ kept: SAVED, holder: null, offers: [] });
  });

  // The claim keeps the lock for the tab, so no other window takes the copy while the reload runs, and its copy is compared only with the text the reload brought, never with the text it replaces.
  test("a claim granted as its tab started a reload keeps its lock and is decided once the tab has loaded", async () => {
    const { b, key } = await grantedAfter((p) => void (tab(p).loading = true));
    const reloading = { kept: stored(key)?.text, holder: manager.holder(name("x")), offers: shown(b) };
    // The reload brought SAVED again: the equal copy names no edit, so it goes.
    tab(b).loading = false;
    await settle(b);

    expect({ reloading, loaded: { kept: stored(key)?.text ?? null, holder: manager.holder(name("x")), offers: shown(b) } }).toEqual({
      reloading: { kept: SAVED, holder: "b", offers: [] },
      loaded: { kept: null, holder: null, offers: [] },
    });
  });

  // An equal copy of the file the tab showed when the claim was made says
  // nothing about the file the tab shows now.
  test("a claim whose tab's path moved before the grant is let go, not decided against the other path's text", async () => {
    holdName(manager, "w", name("x"));
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: SAVED });
    const b = await load();
    await seat(b);
    const waiting = asks(b, "x");
    b.workspace.workspace.info = { root: "/v", label: "v" } as never;
    await settle(b);
    manager.kill("w");
    await settle(b);

    expect({ waiting, kept: stored(key)?.text, holder: manager.holder(name("x")), offers: shown(b) }).toEqual({
      waiting: 2, kept: SAVED, holder: null, offers: [],
    });
  });

  test("a claim that cannot read its key under the grant lets the lock go, and claims it again once it reads", async () => {
    holdName(manager, "w", name("x"));
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    readFault = (k) => (k === key ? new DOMException("closed", "SecurityError") : undefined);
    manager.kill("w");
    await settle(b);
    const unreadable = { holder: manager.holder(name("x")), offers: shown(b) };
    readFault = null;
    storageEvent(b, key, null, localStorage.getItem(key));
    await settle(b);

    expect({ unreadable, again: shown(b).map((o) => o.text) }).toEqual({ unreadable: { holder: null, offers: [] }, again: ["theirs"] });
  });
});

describe("equality", () => {
  test("an inert claimed text copy equal to the loaded text is removed under its lock and not offered", async () => {
    const key = plantText({ path: PATH, id: "same", keyGen: null, text: SAVED });
    const b = await load();
    await seat(b);

    expect({
      offers: shown(b),
      gone: localStorage.getItem(key),
      removedHolding: ops.filter((o) => o.op === "remove" && o.key === key).map((o) => o.holder),
      holder: manager.holder(name("same")),
    }).toEqual({ offers: [], gone: null, removedHolding: ["b"], holder: null });
  });

  test("a claimed replica copy with a queue whose text equals the loaded text is offered and never removed", async () => {
    const copy = queuedCopy("rx", SAVED);
    const key = plantReplica({ path: PATH, id: "rx", copy, lineage: [{ id: "rx", upTo: 2 }] });
    const valid = classifyStored(key, { raw: localStorage.getItem(key) }).class;
    const b = await load();
    await seat(b);

    expect({ valid, offers: shown(b), kept: localStorage.getItem(key) !== null }).toEqual({
      valid: "valid", offers: [{ key, source: "claim", text: SAVED, writer: "gone" }], kept: true,
    });
  });

  // The queue alone holds updates to send, whatever the lineage says.
  test("a claimed replica copy with a queue and no lineage whose text equals the loaded text is offered and never removed", async () => {
    const copy = queuedCopy("rx", SAVED);
    const key = plantReplica({ path: PATH, id: "rx", copy, lineage: [] });
    const valid = classifyStored(key, { raw: localStorage.getItem(key) }).class;
    const b = await load();
    await seat(b);

    expect({ valid, offers: shown(b), kept: localStorage.getItem(key) !== null }).toEqual({
      valid: "valid", offers: [{ key, source: "claim", text: SAVED, writer: "gone" }], kept: true,
    });
  });

  test("a replica copy whose rebuild throws is kept and offered as unchecked text", async () => {
    const copy = queuedCopy("rx", "their text\n");
    const key = plantReplica({ path: PATH, id: "rx", copy, lineage: [{ id: "rx", upTo: 2 }] });
    const b = await load();
    vi.spyOn(b.replica, "restoreFromRecovery").mockImplementation(() => {
      throw new TypeError("the copy does not rebuild");
    });
    await seat(b);

    expect({ offers: shown(b), lineage: offers(b)[0]?.lineage, kept: localStorage.getItem(key) !== null }).toEqual({
      offers: [{ key, source: "unchecked", text: "their text\n", writer: "gone" }], lineage: "unknown", kept: true,
    });
  });

  // A lineage, or a held id other than the copy's allocator, names edits
  // of other ids that may not have landed: the copy is offered, never
  // retired because its text is the loaded text.
  test.each([
    ["a lineage", [{ id: "a", upTo: 1 }], false, false],
    ["a second held id", [], true, false],
    ["neither", [], false, true],
  ] as const)("a claimed replica copy equal to the loaded text with %s is removed only when it has neither", async (_name, lineage, second, removed) => {
    const base = settledCopy("rx", SAVED);
    const copy: ReplicaCopy = second ? { ...base, held: { ...base.held, a: { minted: 2, sentUpTo: 2, landedUpTo: 1, landedEpoch: "e1" } } } : base;
    const key = plantReplica({ path: PATH, id: "rx", copy, lineage: [...lineage] });
    const valid = classifyStored(key, { raw: localStorage.getItem(key) }).class;
    const b = await load();
    await seat(b);

    expect({ valid, offers: shown(b).map((o) => o.source), kept: localStorage.getItem(key) !== null }).toEqual({
      valid: "valid", offers: removed ? [] : ["claim"], kept: !removed,
    });
  });

  test("a replica copy is rebuilt for its offer under an allocator its held ids do not name", async () => {
    const base = settledCopy("rx", "their text\n");
    const copy: ReplicaCopy = { ...base, held: { ...base.held, "recovery-offer": { minted: 1, sentUpTo: 1, landedUpTo: 1, landedEpoch: "e1" } } };
    plantReplica({ path: PATH, id: "rx", copy, lineage: [{ id: "recovery-offer", upTo: 1 }] });
    const b = await load();
    const rebuild = vi.spyOn(b.replica, "restoreFromRecovery");
    await seat(b);

    expect({
      offers: shown(b).map((o) => o.text),
      rebuilt: rebuild.mock.calls.length > 0,
      allocators: rebuild.mock.calls.filter(([, fresh]) => Object.hasOwn(copy.held, fresh)).map(([, fresh]) => fresh),
    }).toEqual({ offers: ["their text\n"], rebuilt: true, allocators: [] });
  });
});

describe("an entry no claim can settle", () => {
  // Every claim of such an entry ends as the last one did, so a page that
  // claimed it again at each refresh would ask for its lock without end.
  test.each([
    ["a value this version cannot check with no text, under a protected key", () => plantUnchecked("q", null), [0, 0, 0, 1], true],
    ["an inert copy equal to the loaded text whose removal fails", () => {
      const key = plantText({ path: PATH, id: "q", keyGen: null, text: SAVED });
      removeFault = (k) => (k === key ? new DOMException("closed", "SecurityError") : undefined);
      return key;
    }, [1, 1, 2, 3], false],
  ] as const)("%s is not claimed again at each refresh, and the path's usable copies are still offered", async (_name, plant, expected, keptWhenBack) => {
    const key = plant();
    const b = await load();
    await seat(b);
    const first = asks(b, "q");
    for (let i = 0; i < 3; i += 1) {
      storageEvent(b, key, null, localStorage.getItem(key));
      await settle(b);
    }
    const later = asks(b, "q");
    const usable = plantText({ path: PATH, id: "u", keyGen: null, text: "usable" });
    storageEvent(b, usable, null, localStorage.getItem(usable));
    await settle(b);
    const offered = shown(b).map((o) => o.text);
    // The key goes and the same bytes come back: what storage holds then is
    // decided afresh, and an equal copy goes once its removal works.
    removeFault = null;
    const raw = localStorage.getItem(key)!;
    localStorage.removeItem(key);
    storageEvent(b, key, raw, null);
    await settle(b);
    localStorage.setItem(key, raw);
    storageEvent(b, key, null, raw);
    await settle(b);
    const back = asks(b, "q");
    const kept = localStorage.getItem(key) !== null;
    // Its writer puts other bytes under the key: those are claimed.
    plantText({ path: PATH, id: "q", keyGen: null, text: "rewritten" });
    storageEvent(b, key, null, localStorage.getItem(key));
    await settle(b);

    expect({ asked: [first, later, back, asks(b, "q")], offered, kept, after: shown(b).map((o) => o.text).sort() }).toEqual({
      asked: expected, offered: ["usable"], kept: keptWhenBack, after: ["rewritten", "usable"],
    });
  });
});

describe("Restore", () => {
  /// A hub on the tab, its pump bound and not started, with one view that composes, so the hub reads busy. The page has the sync module loaded.
  function busyHub(p: Page, id = "t1"): EditorView {
    p.tabDocs.configureTabDocs({
      liveTab: (tabId) => p.tabs.liveFileTabById(tabId) ?? undefined,
      setContent: p.tabs.setTabContent,
      setCaret: p.tabs.setTabCaret,
    });
    const end = p.tabDocs.installTabDoc(tab(p, id), {
      path: PATH, content: tab(p, id).content, mtime: 1, authority_version: 3, authority_epoch: "e1", max_editable_bytes: 1_000_000,
    } as FileResponse);
    if (end !== "created") throw new Error(`no hub: ${end}`);
    if (p.tabDocs.pumpFor(id) === undefined) throw new Error("the hub has no pump");
    const hub = p.tabDocs.hubFor(id)!;
    const view = new EditorView({
      state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }),
      parent: document.body.appendChild(document.createElement("div")),
    });
    Object.defineProperty(view, "composing", { configurable: true, get: () => true });
    if (!hub.busy()) throw new Error("the hub does not read busy");
    return view;
  }

  test.each([
    ["a replacement", "something else entirely\n"],
    ["a deletion only", "line one\n"],
  ])("a busy hub refuses %s and keeps the offer", async (_name, text) => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text });
    const b = await load("b", { sync: true });
    await seat(b);
    const view = busyHub(b);
    const before = shown(b);
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({ answer, before: before.length, after: shown(b), content: tab(b).content, hub: b.tabDocs.hubFor("t1")!.text(), kept: stored(key)?.text }).toEqual({
      answer: "busy", before: 1, after: before, content: SAVED, hub: SAVED, kept: text,
    });
    view.destroy();
  });

  test.each([
    ["a lineage take", () => plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] })],
    ["the confirmation", () => {
      const key = copyKey(copyPath(PATH), "f", 1);
      localStorage.setItem(key, JSON.stringify({
        format: 2, kind: "future", root: "/w", draft: false, part: PATH, id: "f", history: "h", gen: 1, preds: [],
        writtenAt: Date.now(), lock: false, lineage: [], unverifiedLost: [], text: "theirs",
      }));
      return key;
    }],
  ])("typing between the press and the apply, across %s, refuses and keeps the offer and the typing", async (_name, plant) => {
    const key = plant();
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    const pending = restore(b, offer);
    type(b, "typed during the press");
    if (b.confirm.confirmState.open) b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);

    expect({ answer, offers: shown(b).map((o) => o.key), content: tab(b).content, kept: stored(key)?.text }).toEqual({
      answer: "changed", offers: [key], content: "typed during the press", kept: "theirs",
    });
  });

  test("the doubt refuses Restore and Discard and keeps the offer", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    pagehide(b, true);
    const restored = await restore(b, offer);
    const discarded = b.offers.discardCopyOffer(offer);

    expect({ restored, discarded, offers: shown(b).map((o) => o.key), content: tab(b).content, kept: stored(key)?.text }).toEqual({
      restored: "doubt", discarded: "doubt", offers: [key], content: SAVED, kept: "theirs",
    });
  });

  test("a lineage id another window holds refuses Restore and disables it, and its probe enables it once that window lets go", async () => {
    holdName(manager, "w", name("a"));
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    const first = await restore(b, offer);
    const blocked = b.offers.offerBlocked(offer);
    const second = await restore(b, offer);
    const blocking = b.locks.requests.filter((r) => r.name === name("a") && !r.ifAvailable).length;
    manager.kill("w");
    await settle(b);
    const enabled = !b.offers.offerBlocked(offer);
    const third = await restore(b, offer);
    await settle(b);

    expect({ first, blocked, second, blocking, enabled, third, content: tab(b).content, holderA: manager.holder(name("a")) }).toEqual({
      first: "held", blocked: true, second: "held", blocking: 1, enabled: true, third: "applied", content: "theirs", holderA: null,
    });
  });

  test("a page that may be asleep withdraws the probe, so it never holds the name in its sleep, and probes again once it has woken", async () => {
    holdName(manager, "w", name("a"));
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    const first = await restore(b, offer);
    const waiting = manager.waiting(name("a"));
    pagehide(b, true);
    const asleep = { waiting: manager.waiting(name("a")), blocked: b.offers.offerBlocked(offer) };
    // The name's holder goes while the page sleeps, and another window takes the name.
    manager.kill("w");
    await settle(b);
    const free = manager.holder(name("a"));
    holdName(manager, "w2", name("a"));
    pageshow(b, true);
    await settle(b);
    const woken = { waiting: manager.waiting(name("a")), blocked: b.offers.offerBlocked(offer) };
    manager.kill("w2");
    await settle(b);

    expect({ first, waiting, asleep, free, woken, enabled: !b.offers.offerBlocked(offer), holder: manager.holder(name("a")) }).toEqual({
      first: "held", waiting: 1, asleep: { waiting: 0, blocked: true }, free: null, woken: { waiting: 1, blocked: true }, enabled: true, holder: null,
    });
  });

  test("the probe makes no second request for a name a tab of this page already waits on", async () => {
    // Window w holds `a` and left a copy under it for OTHER, which this
    // page's tab of OTHER waits to claim.
    holdName(manager, "w", name("a"));
    plantText({ path: OTHER, id: "a", keyGen: null, text: "w's copy" });
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b, {}, { id: "t2", path: OTHER });
    const offer = offers(b)[0]!;
    const answer = await restore(b, offer);
    const requests = b.locks.requests.filter((r) => r.name === name("a") && !r.ifAvailable).length;
    const waiting = manager.waiting(name("a"));
    manager.kill("w");
    await settle(b);
    // The claim of OTHER's copy holds `a` now; Restore stays disabled until
    // that offer is answered.
    const whileClaimed = { blocked: b.offers.offerBlocked(offer), other: shown(b, "t2").map((o) => o.text) };
    b.offers.discardCopyOffer(offers(b, "t2")[0]!);
    await settle(b);

    expect({ answer, requests, waiting, whileClaimed, blocked: b.offers.offerBlocked(offer) }).toEqual({
      answer: "held", requests: 1, waiting: 1, whileClaimed: { blocked: true, other: ["w's copy"] }, blocked: false,
    });
  });

  test("an unknown lineage asks through the confirmation: Keep it for later keeps the offer, Restore applies it", async () => {
    const key = copyKey(copyPath(PATH), "f", 1);
    localStorage.setItem(key, JSON.stringify({
      format: 2, kind: "future", root: "/w", draft: false, part: PATH, id: "f", history: "h", gen: 1, preds: [],
      writtenAt: Date.now(), lock: false, lineage: [], unverifiedLost: [], text: "theirs",
    }));
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    const cancelled = restore(b, offer);
    const asked = { open: b.confirm.confirmState.open, title: b.confirm.confirmState.title };
    b.confirm.resolveConfirm(false);
    const first = { answer: await cancelled, offers: shown(b).map((o) => o.source), content: tab(b).content };
    const confirmed = restore(b, offer);
    b.confirm.resolveConfirm(true);
    const answer = await confirmed;
    await settle(b);

    expect({ asked, first, answer, content: tab(b).content, gone: localStorage.getItem(key), offers: shown(b) }).toEqual({
      asked: { open: true, title: "Restore text this version could not fully check?" },
      first: { answer: "cancelled", offers: ["unchecked"], content: SAVED },
      answer: "applied", content: "theirs", gone: null, offers: [],
    });
  });

  test("after an apply the tab's own copy is proved before the claimed key is removed under its lock", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    const mark = ops.length;
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);
    const after = ops.slice(mark);
    const own = after.findIndex((o) => o.op === "set" && o.key !== key);
    const removed = after.findIndex((o) => o.op === "remove" && o.key === key);

    expect({
      answer,
      order: own >= 0 && removed > own,
      removedHolding: after[removed]?.holder,
      holder: manager.holder(name("x")),
      stored: b.copies.copyStatus(life(b)).stored,
      offers: shown(b),
    }).toEqual({ answer: "applied", order: true, removedHolding: "b", holder: null, stored: true, offers: [] });
  });

  test("a Restore whose copy cannot be proved leaves the claimed key", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    writeFault = (k) => (k.startsWith("chan:recovery:") && k !== key ? new DOMException("full", "QuotaExceededError") : undefined);
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({ answer, content: tab(b).content, kept: stored(key)?.text, failure: b.copies.copyStatus(life(b)).failure }).toEqual({
      answer: "applied", content: "theirs", kept: "theirs", failure: "quota",
    });
  });

  // The claimed key goes once the restored text's copy is proved;
  // a copy proved later still retires it, or a reload offers the same
  // text twice.
  test("a Restore whose copy is proved only later removes the claimed key then", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    writeFault = (k) => (k.startsWith("chan:recovery:") && k !== key ? new DOMException("full", "QuotaExceededError") : undefined);
    await restore(b, offers(b)[0]!);
    await settle(b);
    writeFault = null;
    const now = b.copies.storeCopyNow(life(b));
    await settle(b);

    expect({ stored: now.stored, gone: localStorage.getItem(key), holder: manager.holder(name("x")) }).toEqual({
      stored: true, gone: null, holder: null,
    });
  });

  // No protected key is removed while a doubt is armed, a claimed key
  // included: the claim may have lost its lock while the page slept.
  test.each([
    ["written again", (_b: Page) => {}],
    ["saved during the doubt", (b: Page) => void (tab(b).saved = tab(b).content)],
  ])("a Restore whose copy is proved only during a doubt removes the claimed key once the doubt ends, the tab's copy %s", async (_name, during) => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    writeFault = (k) => (k.startsWith("chan:recovery:") && k !== key ? new DOMException("full", "QuotaExceededError") : undefined);
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);
    pagehide(b, true);
    writeFault = null;
    freeze(b);
    await settle(b);
    during(b);
    await settle(b);
    const inDoubt = { armed: b.copies.doubtArmed(), kept: stored(key)?.text };
    pageshow(b, true);
    await settle(b);

    expect({ answer, inDoubt, gone: localStorage.getItem(key), holder: manager.holder(name("x")) }).toEqual({
      answer: "applied", inDoubt: { armed: true, kept: "theirs" }, gone: null, holder: null,
    });
  });

  // While a doubt is armed nothing is removed and no key but the page's own
  // writes is read, an unprotected key included.
  test("a Restore of an unprotected copy whose own copy is proved only during a doubt reads and removes nothing until the doubt ends", async () => {
    const key = plantText({ path: PATH, id: "loose", keyGen: 1, text: "theirs" });
    const bystander = plantText({ path: OTHER, id: "other", keyGen: 1, text: "another file's copy" });
    const b = await load();
    await seat(b);
    writeFault = (k) => (k.startsWith("chan:recovery:") && k !== key && k !== bystander ? new DOMException("full", "QuotaExceededError") : undefined);
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);
    pagehide(b, true);
    writeFault = null;
    const reads: string[] = [];
    const mark = ops.length;
    readFault = (k) => {
      if (k.startsWith("chan:recovery:")) reads.push(k);
      return undefined;
    };
    freeze(b);
    await settle(b);
    const written = new Set(ops.slice(mark).filter((o) => o.op === "set").map((o) => o.key));
    const others = reads.filter((k) => !written.has(k));
    readFault = null;
    const inDoubt = { armed: b.copies.doubtArmed(), stored: b.copies.copyStatus(life(b)).stored, wrote: written.size, others, kept: stored(key)?.text };
    pageshow(b, true);
    await settle(b);

    expect({ answer, inDoubt, gone: localStorage.getItem(key), bystander: stored(bystander)?.text }).toEqual({
      answer: "applied", inDoubt: { armed: true, stored: true, wrote: 1, others: [], kept: "theirs" }, gone: null, bystander: "another file's copy",
    });
  });

  // The press may wait on a confirmation for as long as the person reads
  // it: what it decided on is checked again before the text goes in.
  test.each([
    ["the page slept and woke", "doubt", async (b: Page) => {
      pagehide(b, true);
      pageshow(b, true);
      await settle(b);
    }],
    ["the tab moved to another path", "changed", async (b: Page) => {
      tab(b).path = OTHER;
      await settle(b);
    }],
    ["another window removed its key", "gone", async (b: Page, key: string) => {
      const raw = localStorage.getItem(key);
      localStorage.removeItem(key);
      storageEvent(b, key, raw, null);
      await settle(b);
    }],
  ] as const)("a Restore confirmed after %s answers without applying", async (_name, expected, meanwhile) => {
    const key = plantLooseUnchecked("f", "theirs");
    const b = await load();
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    const asked = b.confirm.confirmState.open;
    await meanwhile(b, key);
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);

    expect({ asked, answer, content: tab(b).content }).toEqual({ asked: true, answer: expected, content: SAVED });
  });

  // An unprotected key another window removed is gone, whether or not this
  // page has heard of it yet.
  test("a Restore confirmed after another window removed its key, before this page heard of it, answers gone", async () => {
    const key = plantLooseUnchecked("f", "theirs");
    const b = await load();
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    localStorage.removeItem(key);
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);

    expect({ answer, content: tab(b).content }).toEqual({ answer: "gone", content: SAVED });
  });

  // A key its history moved past stays stored, but the tab offers it no
  // more: the press answers for what the tab offers now.
  test("a Restore confirmed after a successor of its history replaced the offer answers gone, its key still stored", async () => {
    const key = plantLooseUnchecked("f", "theirs");
    const b = await load();
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    const next = copyKey(copyPath(PATH), "f", 2);
    localStorage.setItem(next, JSON.stringify({
      format: 2, kind: "future", root: "/w", draft: false, part: PATH, id: "f", history: "h-f", gen: 2, preds: [],
      writtenAt: Date.now(), lock: false, lineage: [], unverifiedLost: [], text: "theirs, later",
    }));
    storageEvent(b, next, null, localStorage.getItem(next));
    await settle(b);
    const offered = shown(b).map((o) => o.text);
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);

    expect({ offered, answer, content: tab(b).content, kept: localStorage.getItem(key) !== null }).toEqual({
      offered: ["theirs, later"], answer: "gone", content: SAVED, kept: true,
    });
  });

  // An unprotected key rewritten in place holds text the press never saw:
  // applying the old text would remove the new one with the key.
  test("a Restore confirmed after another window rewrote its unprotected key in place answers gone and leaves the new text", async () => {
    const key = plantLooseUnchecked("f", "theirs");
    const b = await load();
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    localStorage.setItem(key, JSON.stringify({ ...stored(key), text: "theirs, rewritten" }));
    storageEvent(b, key, null, localStorage.getItem(key));
    await settle(b);
    const offered = shown(b).map((o) => o.text);
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);

    expect({ offered, answer, content: tab(b).content, kept: stored(key)?.text }).toEqual({
      offered: ["theirs, rewritten"], answer: "gone", content: SAVED, kept: "theirs, rewritten",
    });
  });

  // While the first tab's press waits, a second tab of the path arrives and
  // takes over the extra it pressed: the press answers for its own tab, and
  // the copy stays with the tab that shows it now.
  test.each(["the confirmation", "a lineage take"] as const)("a Restore of an extra another tab took over across %s answers gone and leaves the copy to that tab", async (wait) => {
    const now = Date.now();
    plantText({ path: PATH, id: "x1", keyGen: null, text: "own", writtenAt: now - 1_000 });
    const key = wait === "the confirmation"
      ? plantUnchecked("x2", "the extra", now - 2_000)
      : plantText({ path: PATH, id: "x2", keyGen: null, text: "the extra", writtenAt: now - 2_000, lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    let grant!: () => void;
    b.faults.late = { names: (n) => n === name("a"), until: new Promise<void>((resolve) => (grant = resolve)) };
    await seat(b);
    const before = shown(b).map((o) => o.text);
    const pending = restore(b, offers(b)[1]!);
    await arrive(b, "t2");
    const taken = shown(b, "t2").map((o) => o.text);
    if (b.confirm.confirmState.open) b.confirm.resolveConfirm(true);
    grant();
    const answer = await pending;
    await settle(b);

    expect({ before, taken, answer, content: tab(b).content, t2: shown(b, "t2").map((o) => o.text), kept: stored(key)?.text, holder: manager.holder(name("x2")) }).toEqual({
      before: ["own", "the extra"], taken: ["the extra"], answer: "gone", content: SAVED, t2: ["the extra"], kept: "the extra", holder: "b",
    });
  });

  // A reload keeps the claim's lock but not its offer: what the press read
  // was decided on the text before the reload.
  test("a Restore confirmed while its tab reloads answers gone and leaves the claimed copy", async () => {
    const key = plantUnchecked("q", "theirs");
    const b = await load();
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    const asked = b.confirm.confirmState.open;
    tab(b).loading = true;
    await settle(b);
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);

    expect({ asked, answer, content: tab(b).content, kept: stored(key)?.text, holder: manager.holder(name("q")) }).toEqual({
      asked: true, answer: "gone", content: SAVED, kept: "theirs", holder: "b",
    });
  });

  test("a Restore pressed as its tab starts a reload answers gone and applies nothing", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    tab(b).loading = true;
    const answer = await restore(b, offer);
    await settle(b);

    expect({ answer, content: tab(b).content, kept: stored(key)?.text, holder: manager.holder(name("x")) }).toEqual({
      answer: "gone", content: SAVED, kept: "theirs", holder: "b",
    });
  });

  // The first Restore answered the offer; its key waits for the tab's own
  // copy, and a second press of the offer read before must neither put its
  // text over what the person typed since nor wait on, and disable Restore
  // for, a lineage id another window took since.
  test.each([
    ["no lineage", []],
    ["a lineage id another window holds now", [{ id: "a", upTo: 1 }]],
  ] as const)("a second press of an offer a Restore already answered, with %s, answers gone and keeps the typing", async (_name, lineage) => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [...lineage] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    writeFault = (k) => (k.startsWith("chan:recovery:") && k !== key ? new DOMException("full", "QuotaExceededError") : undefined);
    const first = await restore(b, offer);
    await settle(b);
    holdName(manager, "w", name("a"));
    type(b, "typed after the Restore");
    const second = await restore(b, offer);
    await settle(b);

    expect({ first, second, content: tab(b).content, kept: stored(key)?.text, offers: shown(b), blocked: b.offers.offerBlocked(offer) }).toEqual({
      first: "applied", second: "gone", content: "typed after the Restore", kept: "theirs", offers: [], blocked: false,
    });
  });

  // An offer read before a second tab took its extra over is that tab's
  // now: the press answers at once, before it waits on a lineage id another
  // window holds and disables Restore for it.
  test("a press of an extra another tab took over before it answers gone at once and disables nothing", async () => {
    const now = Date.now();
    plantText({ path: PATH, id: "x1", keyGen: null, text: "own", writtenAt: now - 1_000 });
    const key = plantText({ path: PATH, id: "x2", keyGen: null, text: "the extra", writtenAt: now - 2_000, lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const extra = offers(b)[1]!;
    await arrive(b, "t2");
    holdName(manager, "w", name("a"));
    const answer = await restore(b, extra);
    await settle(b);

    expect({ text: extra.text, answer, blocked: b.offers.offerBlocked(extra), content: tab(b).content, t2: shown(b, "t2").map((o) => o.text), kept: stored(key)?.text, holder: manager.holder(name("x2")) }).toEqual({
      text: "the extra", answer: "gone", blocked: false, content: SAVED, t2: ["the extra"], kept: "the extra", holder: "b",
    });
  });

  // A reload keeps the claim's lock and decides its offer again on the text
  // it brought. A press of the offer read before it, as the reload ends and
  // before that decision, answers at once, before it waits on a lineage id
  // another window holds and disables Restore for it.
  test("a press of a claimed offer as its tab's reload ends, before the claim is decided again, answers gone at once and disables nothing", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    tab(b).loading = true;
    await settle(b);
    holdName(manager, "w", name("a"));
    tab(b).loading = false;
    const answer = await restore(b, offer);
    await settle(b);

    expect({ answer, blocked: b.offers.offerBlocked(offer), content: tab(b).content, offers: shown(b).map((o) => o.text), kept: stored(key)?.text, holder: manager.holder(name("x")) }).toEqual({
      answer: "gone", blocked: false, content: SAVED, offers: ["theirs"], kept: "theirs", holder: "b",
    });
  });

  // While a press waits on its confirmation, a reload decides its claim
  // again on the key's new value: a press of that offer meanwhile is turned
  // away, since one Restore of a tab runs at a time; the first press, once
  // confirmed, answers for an offer the page no longer shows; and a press
  // after it applies the new value.
  test("a press confirmed after its claim was decided again answers gone, and a press of the new offer after it applies", async () => {
    const key = plantUnchecked("q", "theirs");
    const b = await load();
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    const asked = b.confirm.confirmState.open;
    plantText({ path: PATH, id: "q", keyGen: null, text: "theirs, rewritten" });
    tab(b).loading = true;
    await settle(b);
    tab(b).loading = false;
    await settle(b);
    const second = offers(b)[0]!;
    const during = await restore(b, second);
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);
    writeFault = (k) => (k.startsWith("chan:recovery:") && k !== key ? new DOMException("full", "QuotaExceededError") : undefined);
    const later = restore(b, second);
    await settle(b);
    b.confirm.resolveConfirm(true);
    const applied = await later;
    await settle(b);

    expect({ asked, second: second.text, during, answer, applied, content: tab(b).content, kept: stored(key)?.text }).toEqual({
      asked: true, second: "theirs, rewritten", during: "busy", answer: "gone", applied: "applied", content: "theirs, rewritten", kept: "theirs, rewritten",
    });
  });

  // While a press waits on its confirmation, a writer that ignores the lock
  // rewrites the claimed key in place and the tab reloads with its text
  // unchanged, so the claim is decided again on the new value. The press
  // read the old value: it neither puts that text in the tab nor removes
  // the new value with the key, and the offer the tab shows now applies.
  test("a press confirmed after its claim was decided again on a key rewritten in place answers gone and leaves the new value, and the offer shown now applies", async () => {
    const key = plantUnchecked("q", "theirs");
    const b = await load();
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    const asked = b.confirm.confirmState.open;
    localStorage.setItem(key, JSON.stringify({ ...stored(key), text: "theirs, rewritten" }));
    tab(b).loading = true;
    await settle(b);
    tab(b).loading = false;
    await settle(b);
    const now = offers(b)[0]!;
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);
    const stale = { answer, content: tab(b).content, kept: stored(key)?.text, holder: manager.holder(name("q")) };
    const second = restore(b, now);
    b.confirm.resolveConfirm(true);
    const applied = await second;
    await settle(b);

    expect({ asked, now: now.text, stale, applied, content: tab(b).content, gone: localStorage.getItem(key), holder: manager.holder(name("q")) }).toEqual({
      asked: true,
      now: "theirs, rewritten",
      stale: { answer: "gone", content: SAVED, kept: "theirs, rewritten", holder: "b" },
      applied: "applied",
      content: "theirs, rewritten",
      gone: null,
      holder: null,
    });
  });

  // A rewrite in place that keeps the text but names another id in the
  // lineage is another offer: the press took only the ids it read, and the
  // copy now carries edits of an id another window holds.
  test("a press whose lineage take waits while its claim is decided again on a lineage rewritten in place answers gone, and the offer shown now waits for the id it names", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    holdName(manager, "w", name("c"));
    const b = await load();
    let grant!: () => void;
    b.faults.late = { names: (n) => n === name("a"), until: new Promise<void>((resolve) => (grant = resolve)) };
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "c", upTo: 1 }] });
    tab(b).loading = true;
    await settle(b);
    tab(b).loading = false;
    await settle(b);
    const now = offers(b)[0]!;
    grant();
    const answer = await pending;
    await settle(b);
    const fresh = await restore(b, now);
    await settle(b);

    expect({ now: { text: now.text, lineage: now.lineage }, answer, fresh, content: tab(b).content, kept: stored(key)?.lineage, holder: manager.holder(name("x")) }).toEqual({
      now: { text: "theirs", lineage: [{ id: "c", upTo: 1 }] },
      answer: "gone",
      fresh: "held",
      content: SAVED,
      kept: [{ id: "c", upTo: 1 }],
      holder: "b",
    });
  });

  // A press of an offer its claim no longer shows, because the claim was
  // decided again on a value rewritten in place, answers at once, before it
  // waits on a lineage id another window holds and disables Restore for it.
  test("a press of a claimed offer read before its claim was decided again on a key rewritten in place answers gone at once and disables nothing", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs, rewritten", lineage: [{ id: "a", upTo: 2 }] });
    tab(b).loading = true;
    await settle(b);
    tab(b).loading = false;
    await settle(b);
    holdName(manager, "w", name("a"));
    const answer = await restore(b, offer);
    await settle(b);

    expect({ answer, blocked: b.offers.offerBlocked(offer), content: tab(b).content, offers: shown(b).map((o) => o.text), kept: stored(key)?.text, holder: manager.holder(name("x")) }).toEqual({
      answer: "gone", blocked: false, content: SAVED, offers: ["theirs, rewritten"], kept: "theirs, rewritten", holder: "b",
    });
  });

  // A rewrite in place that keeps the text but names another id in the
  // lineage is another offer: a press of the offer read before it answers
  // at once, before it waits on an id of the old lineage that another
  // window holds and disables Restore for it.
  test("a press of a claimed offer read before its claim was decided again on a lineage rewritten in place, its text unchanged, answers gone at once and disables nothing", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "c", upTo: 1 }] });
    tab(b).loading = true;
    await settle(b);
    tab(b).loading = false;
    await settle(b);
    holdName(manager, "w", name("a"));
    const answer = await restore(b, offer);
    await settle(b);

    expect({ answer, blocked: b.offers.offerBlocked(offer), content: tab(b).content, lineages: offers(b).map((o) => o.lineage), kept: stored(key)?.lineage, holder: manager.holder(name("x")) }).toEqual({
      answer: "gone", blocked: false, content: SAVED, lineages: [[{ id: "c", upTo: 1 }]], kept: [{ id: "c", upTo: 1 }], holder: "b",
    });
  });

  // A second press while the first one's lineage take waits is turned away
  // at once, asking for no name, and the first applies once granted.
  test("a press while an earlier press of the same tab waits on a lineage take answers busy and asks for nothing", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }, { id: "c", upTo: 1 }] });
    const b = await load();
    let grantC!: () => void;
    b.faults.late = { names: (n) => n === name("c"), until: new Promise<void>((resolve) => (grantC = resolve)) };
    await seat(b);
    const offer = offers(b)[0]!;
    // The first press takes a and waits on c.
    const first = restore(b, offer);
    await settle(b);
    const asksBefore = asks(b, "a") + asks(b, "c");
    const answer = await restore(b, offer);
    const asksAfter = asks(b, "a") + asks(b, "c");
    await settle(b);
    // The tab's own copy cannot be stored, so the applied claim stays, answered.
    writeFault = (k) => (k.startsWith("chan:recovery:") && k !== key ? new DOMException("full", "QuotaExceededError") : undefined);
    grantC();
    const applied = await first;
    await settle(b);

    expect({ applied, answer, asked: asksAfter - asksBefore, content: tab(b).content, kept: stored(key)?.text, offers: shown(b) }).toEqual({
      applied: "applied", answer: "busy", asked: 0, content: "theirs", kept: "theirs", offers: [],
    });
  });

  test("a Restore whose text equals the saved text removes the offer and its key", async () => {
    const key = plantReplica({ path: PATH, id: "rx", copy: queuedCopy("rx", SAVED), lineage: [{ id: "rx", upTo: 2 }] });
    const b = await load();
    await seat(b, { content: "local edit" });
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({ answer, content: tab(b).content, gone: localStorage.getItem(key), offers: shown(b), needed: b.copies.copyStatus(life(b)).needed }).toEqual({
      answer: "applied", content: SAVED, gone: null, offers: [], needed: false,
    });
  });
});

describe("an offer whose claim the page lost", () => {
  /// Loses the claim of `id` while the page sleeps: the browser lets the page's locks go together and the window `w2` takes the name before the wake check.
  async function loseClaim(b: Page, id: string): Promise<void> {
    pagehide(b, true);
    manager.releaseAll(b.id);
    holdName(manager, "w2", name(id));
    pageshow(b, true);
    await settle(b);
  }

  // The banner reads its offer at a click; an offer read before the loss
  // must remove nothing the page no longer holds.
  test("Discard of an offer read before its claim was lost leaves the key to its new holder", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    await loseClaim(b, "x");
    b.offers.discardCopyOffer(offer);
    await settle(b);

    expect({ kept: stored(key)?.text, holder: manager.holder(name("x")) }).toEqual({ kept: "theirs", holder: "w2" });
  });

  test("a Restore confirmed after a successor superseded its claimed copy answers gone and applies nothing", async () => {
    const key = plantUnchecked("q", "theirs");
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    const pending = restore(b, offer);
    const asked = b.confirm.confirmState.open;
    const next = plantText({ path: PATH, id: "y", keyGen: 1, history: "hy", preds: [{ key, gen: 1 }], text: "their next text" });
    storageEvent(b, next, null, localStorage.getItem(next));
    await settle(b);
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);

    expect({ source: offer.source, asked, answer, content: tab(b).content, offers: shown(b).map((o) => o.text) }).toEqual({
      source: "unchecked", asked: true, answer: "gone", content: SAVED, offers: ["their next text"],
    });
  });

  test("Restore of an offer read before its claim was lost, whose key its new holder removed, answers gone and takes nothing", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    await loseClaim(b, "x");
    const raw = localStorage.getItem(key);
    localStorage.removeItem(key);
    storageEvent(b, key, raw, null);
    await settle(b);
    const answer = await restore(b, offer);
    await settle(b);

    expect({ answer, content: tab(b).content, offers: shown(b), asked: asks(b, "a") }).toEqual({ answer: "gone", content: SAVED, offers: [], asked: 0 });
  });

  test("a Restore confirmed after its claim was lost removes nothing the page no longer holds", async () => {
    const key = plantReplica({ path: PATH, id: "x", copy: queuedCopy("x", "their text\n"), lineage: [{ id: "x", upTo: 2 }] });
    const b = await load();
    vi.spyOn(b.replica, "restoreFromRecovery").mockImplementation(() => {
      throw new TypeError("the copy does not rebuild");
    });
    await seat(b);
    const offer = offers(b)[0]!;
    const pending = restore(b, offer);
    await loseClaim(b, "x");
    b.confirm.resolveConfirm(true);
    const answer = await pending;
    await settle(b);

    expect({ source: offer.source, answer, content: tab(b).content, kept: localStorage.getItem(key) !== null, holder: manager.holder(name("x")) }).toEqual({
      source: "unchecked", answer: "doubt", content: SAVED, kept: true, holder: "w2",
    });
  });
});

describe("a manager that fails mid-life", () => {
  // Lock-capable pages of the same origin may still carry the edits a copy's
  // lineage names, which a page whose manager failed can no longer see:
  // Restore of such a copy stays off there. A page that never had locks (an
  // insecure origin, where no page of it has them) applies the text.
  test("Restore of a copy with a lineage stays off in a secure page whose manager failed", async () => {
    vi.stubGlobal("isSecureContext", true);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    const before = tab(b).content;
    b.faults.request = "throw";
    pageshow(b, false);
    await settle(b);
    const answer = await restore(b, offer);

    expect({ lockFree: b.copies.lockFree(), warned: warn.mock.calls.length > 0, answer, content: tab(b).content }).toEqual({
      lockFree: true, warned: true, answer: "held", content: before,
    });
  });

  test("a Restore confirmed after the manager failed, of a copy whose lineage is unknown, stays off", async () => {
    vi.stubGlobal("isSecureContext", true);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const key = plantLooseUnchecked("f", "theirs");
    const b = await load();
    await seat(b);
    const pending = restore(b, offers(b)[0]!);
    const asked = b.confirm.confirmState.open;
    b.faults.request = "throw";
    focus(b);
    await settle(b);
    b.confirm.resolveConfirm(true);
    const answer = await pending;

    expect({ asked, failed: b.copies.failedMidLife(), answer, content: tab(b).content, kept: stored(key)?.text }).toEqual({
      asked: true, failed: true, answer: "held", content: SAVED, kept: "theirs",
    });
  });

  // A probe asks the failed manager nothing more and will not answer, so
  // the offer it disabled is enabled again; its Restore answers held.
  test("a Restore a held lineage id disabled is enabled again once the manager fails", async () => {
    vi.stubGlobal("isSecureContext", true);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    holdName(manager, "w", name("a"));
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    const first = await restore(b, offer);
    const disabled = b.offers.offerBlocked(offer);
    b.faults.request = "throw";
    focus(b);
    await settle(b);
    const now = offers(b)[0]!;

    expect({ first, disabled, enabled: !b.offers.offerBlocked(offer) && !b.offers.offerBlocked(now), again: await restore(b, now), content: tab(b).content }).toEqual({
      first: "held", disabled: true, enabled: true, again: "held", content: SAVED,
    });
  });

  // Once the manager failed, no claim proves its lock: an offer read
  // before is answered without removing the protected key, and the copy
  // is offered as one whose writer may still be open.
  test.each([
    ["Discard", (b: Page, offer: CopyOffer) => b.offers.discardCopyOffer(offer), "discarded"],
    ["Restore", (b: Page, offer: CopyOffer) => restore(b, offer), "gone"],
  ] as const)("after a failure while not in doubt, the claims are let go and %s of an offer read before removes no protected key", async (_name, act, expected) => {
    vi.stubGlobal("isSecureContext", true);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    b.faults.request = "throw";
    focus(b);
    await settle(b);
    const after = { armed: b.copies.doubtArmed(), offers: shown(b) };
    const answer = await act(b, offer);
    await settle(b);

    expect({
      after,
      answer,
      content: tab(b).content,
      kept: stored(key)?.text,
      removed: ops.filter((o) => o.op === "remove" && o.key === key).length,
    }).toEqual({
      after: { armed: false, offers: [{ key, source: "loose", text: "theirs", writer: "unknown" }] },
      answer: expected,
      content: SAVED,
      kept: "theirs",
      removed: 0,
    });
  });

  // The failed manager's word on a grant is gone, yet the page still gives
  // back the lock of each claim it lets go: a window whose manager works
  // claims the copy, and the failed page, which can prove no lock, still
  // removes no protected key.
  test("after a failure the page lets each claim's lock go to a healthy window and still removes no protected key", async () => {
    vi.stubGlobal("isSecureContext", true);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    const before = manager.holder(name("x"));
    b.faults.request = "throw";
    focus(b);
    await settle(b);
    const after = manager.holder(name("x"));
    const c = await load("c");
    await seat(c);
    const healthy = { holder: manager.holder(name("x")), offers: shown(c) };
    const answer = b.offers.discardCopyOffer(offers(b)[0]!);
    await settle(b);

    expect({
      before,
      failed: b.copies.failedMidLife(),
      after,
      healthy,
      answer,
      kept: stored(key)?.text,
      removed: ops.filter((o) => o.op === "remove" && o.key === key).length,
      holder: manager.holder(name("x")),
    }).toEqual({
      before: "b",
      failed: true,
      after: null,
      healthy: { holder: "c", offers: [{ key, source: "claim", text: "theirs", writer: "gone" }] },
      answer: "discarded",
      kept: "theirs",
      removed: 0,
      holder: "c",
    });
  });

  // A manager that fails while the press asks for a lineage id answers no
  // probe, so nothing would ever enable Restore again.
  test("a Restore whose lineage take finds the manager failing answers held and leaves Restore enabled", async () => {
    vi.stubGlobal("isSecureContext", true);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    b.faults.request = "throw";
    const answer = await restore(b, offer);
    await settle(b);

    expect({
      answer,
      failed: b.copies.failedMidLife(),
      blocked: [offer, ...offers(b)].map((o) => b.offers.offerBlocked(o)),
      content: tab(b).content,
    }).toEqual({ answer: "held", failed: true, blocked: [false, false], content: SAVED });
  });

  test("a page that never had locks restores a copy with a lineage without the gate", async () => {
    plantText({ path: PATH, id: "x", keyGen: 1, text: "theirs", lineage: [{ id: "a", upTo: 1 }] });
    const b = await load("b", { locks: null });
    await seat(b);
    const answer = await restore(b, offers(b)[0]!);

    expect({ answer, content: tab(b).content }).toEqual({ answer: "applied", content: "theirs" });
  });
});

describe("Discard", () => {
  test("removes a claimed key under its lock, then lets the lock go", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load();
    await seat(b);
    const answer = b.offers.discardCopyOffer(offers(b)[0]!);
    await settle(b);

    expect({
      answer,
      gone: localStorage.getItem(key),
      removedHolding: ops.filter((o) => o.op === "remove" && o.key === key).map((o) => o.holder),
      holder: manager.holder(name("x")),
      offers: shown(b),
    }).toEqual({ answer: "discarded", gone: null, removedHolding: ["b"], holder: null, offers: [] });
  });

  test("removes an unprotected key by its key, asking for no lock", async () => {
    const key = plantText({ path: PATH, id: "loose", keyGen: 3, text: "theirs" });
    const b = await load();
    await seat(b);
    b.offers.discardCopyOffer(offers(b)[0]!);
    await settle(b);

    expect({ gone: localStorage.getItem(key), asked: b.locks.requests.filter((r) => r.name === name("loose")).length, offers: shown(b) }).toEqual({
      gone: null, asked: 0, offers: [],
    });
  });

  // A page that cannot prove a lock never removes a
  // protected key; its writer may still be open and rewrite it in place.
  test.each([
    ["Discard", (b: Page) => void b.offers.discardCopyOffer(offers(b)[0]!)],
    ["Restore", (b: Page) => void restore(b, offers(b)[0]!)],
  ])("on a page with no lock manager, %s of a protected copy leaves its key", async (_name, act) => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs" });
    const b = await load("b", { locks: null });
    await seat(b);
    const offered = shown(b).map((o) => ({ source: o.source, writer: o.writer }));
    act(b);
    await settle(b);

    expect({ offered, kept: stored(key)?.text }).toEqual({ offered: [{ source: "loose", writer: "unknown" }], kept: "theirs" });
  });

  // A protected key is removed only under its id's lock; a
  // copy this version cannot check is no exception, and its writer may be
  // a newer release that is still open.
  test("a copy this version cannot check, under a protected key, is claimed: not offered while its writer lives, then offered and discarded under its lock", async () => {
    holdName(manager, "w", name("q"));
    const key = copyKey(copyPath(PATH), "q", null);
    localStorage.setItem(key, JSON.stringify({
      format: 2, kind: "future", root: "/w", draft: false, part: PATH, id: "q", history: "h", gen: 1, preds: [],
      writtenAt: Date.now(), lock: true, lineage: [], unverifiedLost: [], text: "a newer release's copy",
    }));
    const b = await load();
    await seat(b);
    const whileLive = shown(b).map((o) => o.source);
    const keptWhileLive = stored(key)?.text;
    manager.kill("w");
    await settle(b);
    const afterKill = shown(b).map((o) => o.source);
    b.offers.discardCopyOffer(offers(b)[0]!);
    await settle(b);

    expect({ whileLive, keptWhileLive, afterKill, gone: localStorage.getItem(key), holder: manager.holder(name("q")) }).toEqual({
      whileLive: [], keptWhileLive: "a newer release's copy", afterKill: ["unchecked"], gone: null, holder: null,
    });
  });
});

describe("an unprotected copy's writer", () => {
  test("writes each copy under a key of its own, so a Discard of an offer read before its next write leaves that write", async () => {
    const w = await load("w", { locks: null });
    await seat(w, { content: "first text" });
    w.copies.storeCopyNow(life(w));
    const first = recoveryKeys().find((k) => stored(k)?.text === "first text");
    const b = await load();
    await seat(b);
    const offer = offers(b)[0]!;
    type(w, "second text");
    w.copies.storeCopyNow(life(w));
    b.offers.discardCopyOffer(offer);
    await settle(b);

    expect({ offered: offer.key === first, kept: recoveryKeys().map((k) => stored(k)?.text) }).toEqual({ offered: true, kept: ["second text"] });
  });
});
