// @vitest-environment jsdom
//
// A cold load whose lookup meets another file at its path: a tab whose read found no file, restored from the one full replica copy X a closed page left there, looks its file up at A, and the answer is a snapshot of another history whose text U differs from the restored T (a `first` or a `lineage` of another epoch, with nothing queued). The engine would adopt U, so before anything of that answer goes in the page writes T as a copy of its own and reads it back: an unprotected text copy under a fresh id and history that no lifetime owns, names or removes, offered in this page as in any other. Only then does U go in, and X goes by the ordinary rules alone: the adoption's own store names it in `preds`, and it is removed only after that store reads back, under the name the page holds for it. Where storage will not keep the copy, nothing of the answer goes in: T stays unchecked and unsaved, no file probe goes out, and the lookup is dialed again after its backoff, whose answer, once storage has room, keeps T and then installs U. An answer at A in X's own epoch (a resume, or a `gap` with other text) writes no such copy, nor does a later attach once such an answer was taken, nor a rotated `lost` of other text, which asks with T kept. An ordinary attach's answer that adopts U, once a lookup answer the engine could not take ended the lookup, keeps T first too.
//
// X is the copy a closed page really leaves: a clean pumped tab whose file was deleted and proved gone, whose halted pump stored the replica whole under its protected key, with nothing queued, asked or retired, before that page went. Each page is loaded through `openPage` with pumped loads on, over one FakeLockManager and the jsdom localStorage, watched through `watchStorage`. The restoring page runs on fake Date and timers, so the copy's write debounce and the lookup's backoff run only when a test lets time pass.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, hubOf, PATH, pumpedPage, TAB, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, copyPath, openPage, plantText, settle, stored, unload, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";
import { hello, L1, L2, resume, snapshot } from "../__tests__/replicaPump";
import type { DocSocket } from "../__tests__/replicaSync";
import { copyKey, copyPathPrefix, copyUnits, encodeCopy, parseCopyKey, RECOVERY_BUDGET_UNITS } from "./recoveryCodec";
import type { FileTab } from "./tabs.svelte";

const A = PATH;
/// The other file's text at A.
const U = "other\n";
/// A third file's text at A.
const THIRD = "third\n";
/// The clocks the restoring page runs on: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;
/// The copy's write debounce.
const DEBOUNCE_MS = 500;
/// The lookup's backoff before its next dial, and the socket's after an attach it could not follow.
const RETRY_MS = 1_000;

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

function name(id: string): string {
  return `chan:copy:${id}`;
}

/// The protected key of `id`'s copy at `path`.
function keyAt(path: string, id: string): string {
  return copyKey(copyPath(path), id, null);
}

/// Every stored key, read without `getItem`, so a watch on reads does not see it.
function keysNow(): string[] {
  const keys: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) keys.push(localStorage.key(i)!);
  return keys;
}

function present(key: string): boolean {
  return keysNow().includes(key);
}

/// X: the copy a closed page left at A, its id, key and bytes.
interface Left {
  readonly id: string;
  readonly key: string;
  readonly raw: string;
}

/// A page whose clean pumped tab of A is live at version 1 of L1 has its file deleted: the server's `removed`, a files route that finds none and a refused attach prove it gone, the halted pump stores its replica whole, and the page goes. What it left is checked to be inert: DISK at version 1 of L1 under the page's own id, with nothing queued, asked, reset or retired.
async function missingCopy(): Promise<Left> {
  const a = await pumpedPage(manager, "a");
  a.sync!.goLive();
  await settle(a);
  await a.sync!.proveGone(TAB, () => a.sync!.lastDocSocket().deliver({ type: "removed" }), () => settle(a));
  const id = copyIdOf(a);
  const key = keyAt(A, id);
  unload(manager, a);
  const v = stored(key);
  const copy = v?.copy as Record<string, unknown> | undefined;
  expect({
    keys: keysNow().filter((k) => k.startsWith("chan:recovery:")),
    x: { kind: v?.kind, lock: v?.lock, lineage: v?.lineage, unverifiedLost: v?.unverifiedLost },
    copy: { clientId: copy?.clientId, base: copy?.base, synced: copy?.synced, queue: copy?.queue, question: copy?.question },
  }).toEqual({
    keys: [key],
    x: { kind: "replica", lock: true, lineage: [], unverifiedLost: [] },
    copy: { clientId: id, base: { epoch: L1, version: 1 }, synced: DISK, queue: [], question: null },
  });
  return { id, key, raw: localStorage.getItem(key)! };
}

/// A tab of A that is opening, as an open makes one: nothing read yet.
function openingTab(p: Page): FileTab {
  return p.harness.fileTab({ id: TAB, path: A, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" });
}

/// A page of window `client` with replica sync on and an opening tab of A.
async function opening(client: string): Promise<Page> {
  const p = await openPage(manager, client, { sync: true });
  p.harness.resetLayout([openingTab(p)]);
  await settle(p);
  return p;
}

/// Loads the tab from a read that finds no file at A.
async function load404(p: Page): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockRejectedValue(new p.client.ApiError(404, "not found"));
  await p.tabs.reloadTabFromDisk(TAB);
}

function full(): DOMException {
  return new DOMException("the store is full", "QuotaExceededError");
}

function unchecked(p: Page): boolean | undefined {
  return p.tabDocs.replicaReadingOf(tabOf(p))?.unchecked;
}

/// Where each document socket of the page dialed.
function dialed(p: Page): Array<string | null> {
  return p.sync!.docSockets.map((s) => s.param("path"));
}

/// The other file's answer to an attach at A: its hello, then its snapshot of U in another epoch.
function foreign(reset: "first" | "lineage" | "lost"): unknown[] {
  return [hello(), snapshot(U, 1, reset, "unknown", { path: A }, L2)];
}

/// The candidates for the offer-only copy: keys under A's prefix that are unprotected and whose id is neither X's nor a name `p` holds or asked for.
function looseKeysOf(p: Page, x: Left): string[] {
  const prefix = copyPathPrefix(copyPath(A));
  const asked = new Set(p.locks.requests.map((r) => r.name));
  return keysNow().filter((k) => {
    const parts = parseCopyKey(k);
    return k.startsWith(prefix) && parts !== null && parts.gen !== null && parts.id !== x.id && !asked.has(name(parts.id)) && manager.holder(name(parts.id)) !== p.id;
  });
}

/// The offer-only copies stored now: the candidates that hold text.
function offerKeys(p: Page, x: Left): string[] {
  return looseKeysOf(p, x).filter((k) => stored(k)?.kind === "text");
}

interface Run {
  readonly b: Page;
  readonly x: Left;
  readonly watch: StorageWatch;
  /// The lookup at A, out and unanswered.
  readonly lookup: DocSocket;
  /// What a write of a recovery key throws instead of storing it (undefined: it stores).
  fault: ((key: string) => unknown) | null;
  /// Whether a removal of a key does nothing.
  keep: ((key: string) => boolean) | null;
  /// The window holding X's name at each write or removal of a recovery key made while X's key was stored.
  readonly xHolders: Array<string | null>;
}

/// Whether `key` is that of a copy b writes under an id of its own that is neither its allocator's nor X's, at an unprotected key: the offer-only copy's write.
function ownTextWrite(run: Run, key: string): boolean {
  const parts = parseCopyKey(key);
  return parts !== null && parts.gen !== null && parts.id !== copyIdOf(run.b) && parts.id !== run.x.id;
}

/// Refuses every write of a recovery copy, as a full store does.
function refuseAll(key: string): unknown {
  return key.startsWith("chan:recovery:") ? full() : undefined;
}

/// X restored by a cold load of A in page b, the allocator the load leases granted at once: the lookup at A is out and silent. With `refused` every recovery copy write is refused until a test lifts it, so X stays stored; without, the load's own successor under its allocator is written and read back and X is removed after it. `before` runs once X is left and before page b opens.
async function restored(refused: boolean, before: (x: Left) => void = () => {}): Promise<Run> {
  const x = await missingCopy();
  before(x);
  vi.useFakeTimers({ toFake: [...CLOCKS] });
  const b = await opening("b");
  const watch = watchStorage(manager);
  const run: { -readonly [K in keyof Run]: Run[K] } = { b, x, watch, lookup: null as unknown as DocSocket, fault: refused ? refuseAll : null, keep: null, xHolders: [] };
  const sample = (): void => {
    if (present(x.key)) run.xHolders.push(manager.holder(name(x.id)));
  };
  watch.writeFault = (key) => {
    sample();
    return run.fault?.(key);
  };
  watch.removeFault = (key) => {
    sample();
    return run.keep?.(key) ?? false;
  };
  await load404(b);
  await settle(b);
  run.lookup = b.sync!.lastDocSocket();
  return run;
}

/// What the page held at the first step any hub step installed after a delivery: the stored keys, read without `getItem`, whether the pump read unchecked, and how many recovery writes and removals had been made.
interface AtStep {
  readonly keys: string[];
  readonly unchecked: boolean | undefined;
  readonly ops: number;
}

/// Makes a listener of the tab's hub record what the page holds at the first step it installs from now on, before that step goes in.
function atFirstStep(p: Page, watch: StorageWatch): () => AtStep | null {
  const hub = hubOf(p);
  const take = hub.applyStep.bind(hub);
  let seen: AtStep | null = null;
  hub.applyStep = (step) => {
    seen ??= { keys: keysNow(), unchecked: unchecked(p), ops: watch.ops.length };
    take(step);
  };
  return () => seen;
}

/// The name a test gives each recovery key: X, the load's own allocator F (with its generation for an unprotected key), the offer-only copy O.
function labeller(x: Left, f: string, o: string | null): (key: string) => string {
  return (key) => {
    if (key === o) return "O";
    const parts = parseCopyKey(key);
    const who = parts?.id === x.id ? "X" : parts?.id === f ? "F" : key;
    return parts?.gen == null ? who : `${who}~${parts.gen}`;
  };
}

function predsOf(value: string | undefined): unknown {
  return value === undefined ? undefined : (JSON.parse(value) as { preds: unknown }).preds;
}

describe("a cold load whose lookup meets another file at its path", () => {
  test.each([
    { reset: "first", x: "stored" },
    { reset: "first", x: "replaced" },
    { reset: "lineage", x: "stored" },
    { reset: "lineage", x: "replaced" },
  ] as const)("keeps T as an offer-only copy, proved before anything of a $reset snapshot of other text goes in, with X $x; X goes by the ordinary rules alone", async ({ reset, x: state }) => {
    const run = await restored(state === "stored");
    const { b, x, watch } = run;
    const f = copyIdOf(b);
    const lifetime = tabOf(b).tabLifetimeId;
    const before = { lineage: b.replica.lineageOf(hubOf(b).replica()), x: present(x.key), ops: watch.ops.length };
    run.fault = null;
    const step = atFirstStep(b, watch);
    run.lookup.deliver(...foreign(reset));
    await settle(b);
    const offers = offerKeys(b, x);
    const o = offers[0] ?? null;
    const raw = o === null ? null : localStorage.getItem(o);
    const copy = o === null ? null : stored(o);
    const at = step();
    const label = labeller(x, f, o);
    const ops = watch.ops.slice(before.ops);
    const xRemoved = watch.ops.findIndex((op) => op.op === "remove" && op.key === x.key);
    const namedX = watch.ops.findIndex((op) => op.op === "set" && JSON.stringify(predsOf(op.value)) === JSON.stringify([{ key: x.key, gen: 1 }]));
    const histories = keysNow().filter((k) => k !== o && k.startsWith("chan:recovery:")).map((k) => stored(k)?.history);
    const installed = { hub: hubOf(b).text(), unchecked: unchecked(b) };

    // A later edit's write, and the clean settle once its push lands.
    const later = watch.ops.length;
    await typeText(b, `${U}more\n`);
    await vi.advanceTimersByTimeAsync(DEBOUNCE_MS);
    await settle(b);
    b.sync!.land(run.lookup);
    await settle(b);
    await vi.advanceTimersByTimeAsync(DEBOUNCE_MS);
    await settle(b);
    const afterOps = watch.ops.slice(later);
    const offer = b.offers.copyOffers(lifetime).find((c) => c.key === o);

    expect({
      offers: offers.length,
      atStep: { stored: o !== null && at?.keys.includes(o), written: o !== null && watch.ops.slice(0, at?.ops ?? 0).some((op) => op.op === "set" && op.key === o), unchecked: at?.unchecked },
      copy: {
        kind: copy?.kind, lock: copy?.lock, gen: copy?.gen, preds: copy?.preds, text: copy?.text, lineage: copy?.lineage, unverifiedLost: copy?.unverifiedLost,
        ownHistory: copy !== null && !histories.includes(copy.history), ownId: copy !== null && copy.id !== x.id && copy.id !== f,
      },
      x: { before: before.x, namedFirst: namedX >= 0 && namedX < xRemoved, holders: [...new Set(run.xHolders)], now: present(x.key) },
      ops: ops.map((op) => `${op.op} ${label(op.key)}`),
      installed,
      later: {
        ops: afterOps.map((op) => `${op.op} ${label(op.key)}`),
        named: afterOps.filter((op) => JSON.stringify(predsOf(op.value) ?? []).includes(o ?? "-")).length,
        same: o !== null && localStorage.getItem(o) === raw,
      },
      offer: offer === undefined ? null : { source: offer.source, text: offer.text },
    }).toEqual({
      offers: 1,
      atStep: { stored: true, written: true, unchecked: true },
      copy: { kind: "text", lock: false, gen: 1, preds: [], text: DISK, lineage: before.lineage, unverifiedLost: [], ownHistory: true, ownId: true },
      x: { before: state === "stored", namedFirst: true, holders: ["b"], now: false },
      ops: state === "stored" ? ["set O", "set F", "remove X", "remove F"] : ["set O", "set F", "remove F"],
      installed: { hub: U, unchecked: false },
      later: { ops: ["set F", "remove F"], named: 0, same: true },
      offer: { source: "loose", text: DISK },
    });
  });

  // The units an offer-only copy of DISK takes at A, its ids and time spelled at their real lengths.
  function offerUnits(): number {
    const id = "0".repeat(36);
    const path = copyPath(A);
    return copyUnits(copyKey(path, id, 1), encodeCopy({
      format: 2, kind: "text", ...path, id, history: id, gen: 1, preds: [], writtenAt: Date.now(), lock: false, lineage: [], unverifiedLost: [], text: DISK,
    }));
  }

  /// A text copy at another path, planted before page b loads, so b's ledger counts it from its install: with X it leaves room for less than half the offer-only copy, which would fit the budget alone.
  function fillLedger(x: Left): string {
    const at = { path: "notes/elsewhere.md", id: "elsewhere", keyGen: 1 };
    const target = RECOVERY_BUDGET_UNITS - copyUnits(x.key, x.raw) - Math.floor(offerUnits() / 2);
    const key = plantText({ ...at, text: "" });
    const empty = copyUnits(key, localStorage.getItem(key)!);
    return plantText({ ...at, text: "a".repeat(target - empty) });
  }

  test.each([
    {
      name: "storage refuses its write as full",
      plant: (_x: Left): string | null => null,
      refuse: (run: Run) => {
        run.fault = (key) => (ownTextWrite(run, key) ? full() : undefined);
      },
      free: (run: Run, _planted: string | null) => {
        run.fault = null;
      },
    },
    {
      name: "its write does not read back",
      plant: (_x: Left): string | null => null,
      refuse: (run: Run) => {
        const written = new Set<string>();
        run.fault = (key) => {
          if (ownTextWrite(run, key)) written.add(key);
          return undefined;
        };
        run.watch.readFault = (key) => written.has(key);
      },
      free: (run: Run, _planted: string | null) => {
        run.fault = null;
        run.watch.readFault = null;
      },
    },
    {
      name: "the ledger has no room for it beside another path's copy",
      plant: (x: Left): string | null => fillLedger(x),
      refuse: (run: Run) => {
        run.fault = null;
      },
      free: (_run: Run, planted: string | null) => {
        localStorage.removeItem(planted!);
      },
    },
  ])("installs nothing of another file's answer while T's offer-only copy cannot be kept ($name), and keeps T then installs once storage has room", async ({ plant, refuse, free }) => {
    let planted: string | null = null;
    const run = await restored(true, (x) => (planted = plant(x)));
    const { b, x } = run;
    refuse(run);
    const probe = vi.spyOn(b.client.api, "probeFile");
    const synced = b.tabDocs.replicaSynced(TAB);
    run.lookup.deliver(...foreign("first"));
    await settle(b);
    const refused = {
      hub: hubOf(b).text(),
      synced: b.tabDocs.replicaSynced(TAB) === synced,
      unchecked: unchecked(b),
      unsaved: b.tabs.holdsUnsavedText(tabOf(b)),
      offers: offerKeys(b, x).length,
      dials: dialed(b),
    };
    await vi.advanceTimersByTimeAsync(RETRY_MS - 1);
    await settle(b);
    const early = dialed(b);
    await vi.advanceTimersByTimeAsync(1);
    await settle(b);
    const late = dialed(b);
    free(run, planted);
    const step = atFirstStep(b, run.watch);
    b.sync!.lastDocSocket().deliver(...foreign("first"));
    await settle(b);
    const offers = offerKeys(b, x);
    const at = step();

    expect({
      refused,
      early,
      late,
      probes: probe.mock.calls.length,
      kept: { offers: offers.length, text: offers.map((k) => stored(k)?.text), first: offers.length === 1 && at?.keys.includes(offers[0]!), hub: hubOf(b).text(), unchecked: unchecked(b) },
    }).toEqual({
      refused: { hub: DISK, synced: true, unchecked: true, unsaved: true, offers: 0, dials: [A] },
      early: [A],
      late: [A, A],
      probes: 0,
      kept: { offers: 1, text: [DISK], first: true, hub: U, unchecked: false },
    });
  });

  // Controls: an answer at A in X's own epoch is the file's, so nothing more is kept, and once an answer was taken the tab is as any other: a later attach that meets another file adopts its text with nothing kept.
  test.each([
    { name: "resumes at A in its epoch", answer: [hello(), resume(1, L1)], hub: DISK, ops: ["remove F"] },
    { name: "answers a `gap` of its epoch at A holding other text, which the engine adopts", answer: [hello(), snapshot(U, 1, "gap", "unknown", { path: A }, L1)], hub: U, ops: ["set F", "remove F"] },
  ])("writes no offer-only copy when the lookup $name, nor when a later attach meets another file", async ({ answer, hub, ops }) => {
    const run = await restored(false);
    const { b, x, watch } = run;
    const from = watch.ops.length;
    run.lookup.deliver(...answer);
    await settle(b);
    const label = labeller(x, copyIdOf(b), null);
    const first = { offers: offerKeys(b, x), ops: watch.ops.slice(from).map((op) => `${op.op} ${label(op.key)}`), hub: hubOf(b).text(), unchecked: unchecked(b) };
    // The socket drops, and the next attach at A meets a third text in another epoch.
    run.lookup.onclose?.({ code: 1006 });
    await settle(b);
    await vi.advanceTimersByTimeAsync(RETRY_MS);
    await settle(b);
    b.sync!.lastDocSocket().deliver(hello(), snapshot(THIRD, 1, "first", "unknown", { path: A }, L2));
    await settle(b);

    expect({ first, later: { dials: dialed(b), offers: offerKeys(b, x), hub: hubOf(b).text() } }).toEqual({
      first: { offers: [], ops, hub, unchecked: false },
      later: { dials: [A, A], offers: [], hub: THIRD },
    });
  });

  // Control: a rotated `lost` of other text asks, so T stays in the tab.
  test("writes no offer-only copy when the lookup answers a `lost` of another epoch holding other text: a question opens with T kept", async () => {
    const run = await restored(false);
    const { b, x } = run;
    run.lookup.deliver(...foreign("lost"));
    await settle(b);
    const r = hubOf(b).replica();

    expect({ offers: offerKeys(b, x), hub: hubOf(b).text(), question: r.question?.theirs.text.toString() ?? null }).toEqual({ offers: [], hub: DISK, question: U });
  });

  test("keeps T before an ordinary attach's answer adopts other text, once a lookup answer the engine could not take ended the lookup", async () => {
    const run = await restored(false);
    const { b, x, watch } = run;
    // A resume of X's epoch at a position the replica does not hold: the engine takes it at the address and asks to attach again.
    run.lookup.deliver(hello(), resume(2, L1));
    await settle(b);
    await vi.advanceTimersByTimeAsync(RETRY_MS);
    await settle(b);
    const attach = b.sync!.lastDocSocket();
    attach.deliver(hello());
    await settle(b);
    const step = atFirstStep(b, watch);
    attach.deliver(snapshot(U, 1, "first", "unknown", { path: A }, L2));
    await settle(b);
    const offers = offerKeys(b, x);
    const at = step();

    expect({
      dials: dialed(b),
      offers: offers.length,
      text: offers.map((k) => stored(k)?.text),
      atStep: { stored: offers.length === 1 && at?.keys.includes(offers[0]!), unchecked: at?.unchecked },
      hub: hubOf(b).text(),
    }).toEqual({ dials: [A, A], offers: 1, text: [DISK], atStep: { stored: true, unchecked: true }, hub: U });
  });
});
