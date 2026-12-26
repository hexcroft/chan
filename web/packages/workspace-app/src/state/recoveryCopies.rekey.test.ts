// @vitest-environment jsdom
//
// The recovery copy of a pumped tab whose pump follows its file to a new path. In the turn the tab moves there, its copy is written at the new path's key, in the history it had, at its next generation, naming the old path's key at that key's generation, and read back; only then does the old key go. A write that does not read back keeps the old key and says so, a removal that fails is tried again at the next write, a doubt writes under its own id and removes nothing, a return to the path the tab left writes its key again without naming it as its own predecessor, and a listener of the store's step that closes or moves the tab ends the turn there. A folder's documents each keep their own copy. A store that fails at the tab's caret, which moves in the same turn, costs the move only the caret. A load the move leaves clean keeps none.
//
// Each page is loaded through `openPage` with replica sync on (`pumpedPage`): the real tab, registry, offers, sync module and pump, over one FakeLockManager and the jsdom localStorage, watched through `watchStorage`. The document socket is a fake behind the transport's factory; where the factory refuses one, the sync route is a stub of `api.docSync`. Fake timers keep the copy's debounce from running unasked, so what is stored right after the probe's answer is what that turn stored.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, fileAnswer, hubOf, PATH, pumpedPage, TAB, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, copyPath, freeze, openPage, recoveryKeys, ROOT, settle, stored, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";
import { diskState, echo, hello, L1, resume, snapshot } from "../__tests__/replicaPump";
import type { DocSocket } from "../__tests__/replicaSync";
import { copyKey, parseCopyKey } from "./recoveryCodec";
import type { Mirror } from "./replica/mirror";
import { ATTACH_RETRY_MIN_MS } from "./replica/pump";
import type { PushFrame } from "./replica/wire";

const B = "notes/b.md";
const C = "notes/c.md";
const AWAY = "4d".repeat(16);
const BACK = "5e".repeat(16);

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

function moved(from: string, to: string, done: boolean, intent = AWAY): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: intent, done };
}

/// The protected key of `id`'s copy at `path`.
function keyAt(path: string, id: string): string {
  return copyKey(copyPath(path), id, null);
}

/// Whether storage holds `key`, read without `getItem`, so a watch on reads does not see it.
function present(key: string): boolean {
  for (let i = 0; i < localStorage.length; i += 1) if (localStorage.key(i) === key) return true;
  return false;
}

/// What a test reads of a stored copy: its form, path, history, generation, predecessors and key form.
interface StoredCopy {
  kind: unknown;
  part: unknown;
  history: unknown;
  gen: number;
  preds: unknown;
  lock: unknown;
}

function copyAt(key: string): StoredCopy | null {
  const v = stored(key);
  if (v === null) return null;
  return { kind: v.kind, part: v.part, history: v.history, gen: v.gen as number, preds: v.preds, lock: v.lock };
}

/// The writes and removals of recovery keys in `watch` from `from` on, each as its op and the name `names` gives its key.
function opsOf(watch: StorageWatch, from: number, names: Record<string, string>): string[] {
  return watch.ops.slice(from).map((o) => `${o.op} ${names[o.key] ?? o.key}`);
}

/// The highest number of `id` that the replica stored at `key` had sent.
function sentUpTo(key: string, id: string): number | null {
  const copy = stored(key)?.copy as { held: Record<string, { sentUpTo: number }> } | undefined;
  return copy?.held[id]?.sentUpTo ?? null;
}

/// The numbers the tab's queue holds.
function queued(p: Page): number[] {
  return p.replica.queueOf(hubOf(p).replica()).map((u) => u.seq);
}

/// Makes a listener of `hub`'s steps run `act` at the first step from now on that marks a revision stored, the step a store of the replica whole takes; answers whether it ran.
function atStoreStep(hub: Mirror, act: () => void): () => boolean {
  const take = hub.applyStep.bind(hub);
  let ran = false;
  hub.applyStep = (step) => {
    const before = hub.replica().storedRevision;
    take(step);
    if (!ran && hub.replica().storedRevision !== before) {
      ran = true;
      act();
    }
  };
  return () => ran;
}

interface Probing {
  p: Page;
  /// The probe of the new path, out and unanswered.
  probe: DocSocket;
  /// `one`'s push, sent at the old path and never answered.
  pushed: PushFrame;
  /// The tab's allocator, its copies' id.
  id: string;
  /// The copy's key at the old path and at the new one.
  old: string;
  next: string;
}

/// A pumped tab at PATH whose socket is live, with `one` typed and pushed and left unanswered when the server says the file moved to `to`; unless `clean`, `two` is typed while it follows, so the tab still needs a copy once the probe lands `one`. The debounce stores the copy at PATH, the lookup there is redirected to `to`, and the probe of `to` is out.
async function probing(to = B, clean = false): Promise<Probing> {
  const p = await pumpedPage(manager, "a");
  const live = p.sync!.goLive(p.sync!.lastDocSocket());
  await settle(p);
  await typeText(p, `${DISK}one\n`);
  const pushed = live.lastPush();
  live.deliver(moved(PATH, to, false));
  await settle(p);
  if (!clean) await typeText(p, `${DISK}one\ntwo\n`);
  await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
  await settle(p);
  const lookup = p.sync!.lastDocSocket();
  expect(lookup.param("path")).toBe(PATH);
  lookup.deliver(hello(), moved(PATH, to, true));
  await settle(p);
  const probe = p.sync!.lastDocSocket();
  expect(probe.param("path")).toBe(to);
  const id = copyIdOf(p);
  return { p, probe, pushed, id, old: keyAt(PATH, id), next: keyAt(to, id) };
}

describe("a pumped tab its pump follows to a new path", () => {
  test("keeps its copy's history at the move: in the turn the tab moves, one copy at the new path in the same history at the next generation, naming the old key at its generation, and nothing written at the old path", async () => {
    const t = await probing();
    const before = copyAt(t.old)!;
    const watch = watchStorage(manager);
    t.probe.deliver(hello(), echo(t.pushed));
    const inTurn = {
      path: tabOf(t.p).path,
      keys: recoveryKeys(),
      copy: copyAt(t.next),
      queued: queued(t.p),
      sentWhenStored: sentUpTo(t.next, t.id),
      pushed: t.probe.pushes().map((p) => p.updates.map((u) => u.seq)),
    };
    await vi.advanceTimersByTimeAsync(1_000);
    await settle(t.p);

    expect({ inTurn, atOld: watch.ops.filter((o) => o.op === "set" && o.key === t.old).length }).toEqual({
      inTurn: {
        path: B,
        keys: [t.next],
        copy: { kind: "replica", part: B, history: before.history, gen: before.gen + 1, preds: [{ key: t.old, gen: before.gen }], lock: true },
        queued: [2],
        sentWhenStored: 1,
        pushed: [[2]],
      },
      atOld: 0,
    });
  });

  test("removes the old key only after the new one reads back: the old key is still stored when the new key is read back, and goes in the same turn", async () => {
    const t = await probing();
    const watch = watchStorage(manager);
    let atReadBack: { old: boolean } | null = null;
    watch.readFault = (key) => {
      if (key === t.next && atReadBack === null && watch.ops.some((o) => o.op === "set" && o.key === t.next)) atReadBack = { old: present(t.old) };
      return false;
    };
    t.probe.deliver(hello(), echo(t.pushed));

    expect({ atReadBack, ops: opsOf(watch, 0, { [t.old]: "old", [t.next]: "new" }), keys: recoveryKeys() }).toEqual({
      atReadBack: { old: true },
      ops: ["set new", "remove old"],
      keys: [t.next],
    });
  });

  test("whose write at the new path does not read back: the old key keeps its bytes, the tab says its copy is not kept, and the tab stays moved", async () => {
    const t = await probing();
    const bytes = localStorage.getItem(t.old);
    const watch = watchStorage(manager);
    watch.readFault = (key) => key === t.next;
    t.probe.deliver(hello(), echo(t.pushed));
    const status = t.p.copies.copyStatus(tabOf(t.p).tabLifetimeId);

    expect({
      path: tabOf(t.p).path,
      old: localStorage.getItem(t.old) === bytes,
      ops: opsOf(watch, 0, { [t.old]: "old", [t.next]: "new" }),
      status: { stored: status.stored, failure: status.failure },
    }).toEqual({
      path: B,
      old: true,
      ops: ["set new", "set new"],
      status: { stored: false, failure: "error" },
    });
  });

  test("whose removal of the old key fails: the new copy stands and the old key stays, removed at the next write", async () => {
    const t = await probing();
    const watch = watchStorage(manager);
    watch.removeFault = (key) => key === t.old;
    t.probe.deliver(hello(), echo(t.pushed));
    const inTurn = { keys: recoveryKeys(), copy: copyAt(t.next)?.gen };
    watch.removeFault = null;
    await typeText(t.p, `${DISK}one\ntwo\nthree\n`);
    vi.advanceTimersByTime(500);
    await settle(t.p);

    expect({ inTurn, keys: recoveryKeys(), copy: copyAt(t.next)?.preds }).toEqual({
      inTurn: { keys: [t.next, t.old].sort(), copy: 2 },
      keys: [t.next],
      copy: [{ key: t.old, gen: 1 }],
    });
  });

  test("under a doubt, with input typed while it holds: the copy goes to the new path under the doubt's own id, as text with that input, in the same history at the next generation, and nothing is removed", async () => {
    const t = await probing();
    const before = copyAt(t.old)!;
    freeze(t.p);
    await settle(t.p);
    t.p.tabs.setTabContentByPerson(tabOf(t.p), `${DISK}one\ntwo\nheld\n`);
    t.p.flush();
    const held = hubOf(t.p).replica().heldInput !== null;
    const watch = watchStorage(manager);
    t.probe.deliver(hello(), echo(t.pushed));
    const added = recoveryKeys().filter((k) => k !== t.old);
    const written = added.length === 1 ? stored(added[0]!) : null;
    const proved = t.p.copies.copyFieldsOf(tabOf(t.p).tabLifetimeId).storageKey;

    expect({
      held,
      path: tabOf(t.p).path,
      old: present(t.old),
      added: added.map((k) => {
        const parts = parseCopyKey(k)!;
        return { part: parts.part, proved: k === proved, otherId: parts.id !== t.id, gen: parts.gen };
      }),
      copy: written === null ? null : { kind: written.kind, text: written.text, history: written.history, gen: written.gen, preds: written.preds, lock: written.lock },
      removed: watch.ops.filter((o) => o.op === "remove").length,
    }).toEqual({
      held: true,
      path: B,
      old: true,
      added: [{ part: B, proved: true, otherId: true, gen: before.gen + 1 }],
      copy: { kind: "text", text: `${DISK}one\ntwo\nheld\n`, history: before.history, gen: before.gen + 1, preds: [{ key: t.old, gen: before.gen }], lock: false },
      removed: 0,
    });
  });

  test("that follows it back to the path it left, whose key there could not be removed: the copy is written at that key again, naming the key it leaves and never itself", async () => {
    const t = await probing();
    const watch = watchStorage(manager);
    // The key at the path the tab leaves stays owned while its removal fails.
    watch.removeFault = (key) => key === t.old;
    t.probe.deliver(hello(), echo(t.pushed));
    await settle(t.p);
    await typeText(t.p, `${DISK}one\ntwo\nthree\n`);
    vi.advanceTimersByTime(500);
    await settle(t.p);
    const atB = t.probe.lastPush();
    t.probe.deliver(moved(B, PATH, false, BACK));
    await settle(t.p);
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    await settle(t.p);
    const lookup = t.p.sync!.lastDocSocket();
    expect(lookup.param("path")).toBe(B);
    lookup.deliver(hello(), moved(B, PATH, true, BACK));
    await settle(t.p);
    const back = t.p.sync!.lastDocSocket();
    expect(back.param("path")).toBe(PATH);
    const leaving = copyAt(t.next)!;
    back.deliver(hello(), echo(atB));

    expect({ path: tabOf(t.p).path, keys: recoveryKeys(), copy: copyAt(t.old) }).toEqual({
      path: PATH,
      keys: [t.old],
      copy: { kind: "replica", part: PATH, history: leaving.history, gen: leaving.gen + 1, preds: [{ key: t.next, gen: leaving.gen }], lock: true },
    });
  });
});

// The tab's caret moves in the same turn, ahead of its path and copy, and is the one thing a failing store may cost it.
describe("a pumped tab its pump follows to a new path while the store fails at its caret", () => {
  /// The caret store's keys: the caret kept for each file, and the key its probe writes to learn whether the store takes a write.
  const caretStore = (key: string): boolean => key.startsWith("chan:caret-index") || key === "__chan_caret_index_probe__";
  /// The caret kept for each file alone.
  const caretEntry = (key: string): boolean => key.startsWith("chan:caret-index");
  const full = () => new DOMException("the store is full", "QuotaExceededError");
  const denied = () => new DOMException("the store is unavailable", "SecurityError");

  /// Keeps the caret `from`-`to` for `path` in the store, under the key and in the form the page writes it.
  function keepCaret(path: string, from: number, to: number): void {
    localStorage.setItem(`chan:caret-index:${ROOT}:${path}`, JSON.stringify({ from, to, updatedAt: Date.now(), path }));
  }

  /// Makes `method` of the store throw what `fault` gives for each key `at` names, and act as ever for any other key; the spy ends it.
  function failAt(method: "setItem" | "getItem" | "removeItem", at: (key: string) => boolean, fault: () => unknown): { mockRestore(): void } {
    const real: (this: Storage, ...args: string[]) => unknown = Storage.prototype[method];
    return vi.spyOn(Storage.prototype, method).mockImplementation(function (this: Storage, ...args: string[]) {
      if (at(args[0]!)) throw fault();
      return real.apply(this, args);
    } as never);
  }

  type Fault = () => { mockRestore(): void }[];
  test.each<[string, "waiting" | "kept", Fault, { from: number; to: number } | null]>([
    ["full, its probe and every write refused, with a write still waiting at the old path", "waiting", () => [failAt("setItem", caretStore, full)], null],
    ["refusing a read of the caret kept at the old path", "kept", () => [failAt("getItem", caretEntry, denied)], null],
    ["refusing the removal of the old path's caret, with a write still waiting there", "waiting", () => [failAt("removeItem", caretEntry, denied)], { from: 3, to: 4 }],
    ["full at the new path's caret, whose sweep for room cannot read the store", "waiting", () => [failAt("setItem", caretEntry, full), failAt("getItem", caretEntry, denied)], null],
    ["that takes every write, with a write still waiting at the old path (control)", "waiting", () => [], { from: 3, to: 4 }],
  ])("a store %s: the tab moves, its copy is stored at the new path in that turn, and the old path's caret never comes back", async (_what, kept, fault, moved) => {
    const t = await probing();
    const caret = await import("./caretIndex");
    // Another file's caret, which a sweep of the store reads.
    keepCaret("notes/c.md", 1, 1);
    if (kept === "waiting") caret.recordCaret(PATH, 3, 4);
    else keepCaret(PATH, 3, 4);
    const before = copyAt(t.old)!;
    const faults = fault();
    let thrown: unknown = null;
    try {
      t.probe.deliver(hello(), echo(t.pushed));
    } catch (e) {
      thrown = e;
    }
    const inTurn = {
      thrown,
      path: tabOf(t.p).path,
      keys: recoveryKeys(),
      copy: copyAt(t.next),
      pushed: t.probe.pushes().map((p) => p.updates.map((u) => u.seq)),
    };
    // The store takes writes again, as one does once room is made: a timer left armed at the old path would write there now.
    for (const f of faults) f.mockRestore();
    await vi.advanceTimersByTimeAsync(1_000);
    await settle(t.p);

    expect({ inTurn, caret: { old: caret.readCaret(PATH), moved: caret.readCaret(B) } }).toEqual({
      inTurn: {
        thrown: null,
        path: B,
        keys: [t.next],
        copy: { kind: "replica", part: B, history: before.history, gen: before.gen + 1, preds: [{ key: t.old, gen: before.gen }], lock: true },
        pushed: [[2]],
      },
      caret: { old: null, moved },
    });
  });
});

describe("a listener of the store's step at the move", () => {
  test("that closes the tab: the copy at the new path is the one copy left, and the tab is gone", async () => {
    const t = await probing();
    const lifetime = tabOf(t.p).tabLifetimeId;
    const closed = atStoreStep(hubOf(t.p), () => {
      t.p.harness.resetLayout([]);
      t.p.copies.endTabLifetime(lifetime);
    });
    const before = copyAt(t.old)!;
    t.probe.deliver(hello(), echo(t.pushed));

    expect({ closed: closed(), open: t.p.harness.readTab(TAB) ?? null, keys: recoveryKeys(), copy: copyAt(t.next) }).toEqual({
      closed: true,
      open: null,
      keys: [t.next],
      copy: { kind: "replica", part: B, history: before.history, gen: before.gen + 1, preds: [{ key: t.old, gen: before.gen }], lock: true },
    });
  });

  test("that moves the tab on: the turn ends there, with both keys kept, no store told and nothing sent, and the next write at the tab's path supersedes both", async () => {
    const t = await probing();
    const lifetime = tabOf(t.p).tabLifetimeId;
    const told: string[] = [];
    t.p.copies.onLifetimeChange((event, id) => {
      if (id === lifetime && event === "stored") told.push(event);
    });
    const ran = atStoreStep(hubOf(t.p), () => {
      tabOf(t.p).path = C;
    });
    t.probe.deliver(hello(), echo(t.pushed));
    const inTurn = { ran: ran(), path: tabOf(t.p).path, keys: recoveryKeys(), told: [...told], pushes: t.probe.pushes().length };
    await settle(t.p);
    vi.advanceTimersByTime(500);
    await settle(t.p);
    const atC = keyAt(C, t.id);

    expect({ inTurn, keys: recoveryKeys(), preds: copyAt(atC)?.preds }).toEqual({
      inTurn: { ran: true, path: C, keys: [t.next, t.old].sort(), told: [], pushes: 0 },
      keys: [atC],
      preds: expect.arrayContaining([{ key: t.old, gen: 1 }, { key: t.next, gen: 2 }]),
    });
  });
});

describe("a folder whose documents move together", () => {
  const SUB = "notes/dir/sub/a.md";
  const TOP = "notes/dir/b.md";
  const OTHER = "t2";

  test("each tab follows its own move and stores its own copy at its own new key, in its own history", async () => {
    const p = await openPage(manager, "a", { sync: true });
    const blank = { content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" as const };
    p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: SUB, ...blank }), p.harness.fileTab({ id: OTHER, path: TOP, ...blank })]);
    await settle(p);
    vi.spyOn(p.client.api, "readStream").mockImplementation(async (path: string) => ({ ...fileAnswer(DISK), path }));
    const sockets: Record<string, DocSocket> = {};
    const pushed: Record<string, PushFrame> = {};
    for (const [id, path] of [[TAB, SUB], [OTHER, TOP]] as const) {
      await p.tabs.reloadTabFromDisk(id);
      await settle(p);
      sockets[id] = p.sync!.goLive(p.sync!.lastDocSocket());
      await settle(p);
      expect(sockets[id]!.param("path")).toBe(path);
    }
    for (const id of [TAB, OTHER]) {
      expect(p.tabs.setTabContentByPerson(p.harness.readTab(id)!, `${DISK}${id}\n`)).toBe("applied");
      await settle(p);
      pushed[id] = sockets[id]!.lastPush();
    }
    const to = (path: string) => path.replace("notes/dir/", "notes/dir2/");
    for (const [id, path] of [[TAB, SUB], [OTHER, TOP]] as const) sockets[id]!.deliver(moved(path, to(path), false));
    await settle(p);
    for (const id of [TAB, OTHER]) {
      expect(p.tabs.setTabContentByPerson(p.harness.readTab(id)!, `${DISK}${id}\nmore\n`)).toBe("applied");
      await settle(p);
    }
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    await settle(p);
    for (const s of p.sync!.docSockets.slice(2)) s.deliver(hello(), moved(s.param("path")!, to(s.param("path")!), true));
    await settle(p);
    const probes = p.sync!.docSockets.slice(4);
    const lifetimeOf = (id: string) => p.harness.readTab(id)!.tabLifetimeId;
    const idOf = (id: string) => p.copies.copyFieldsOf(lifetimeOf(id)).copyId!;
    const ids: Record<string, string> = { [TAB]: idOf(TAB), [OTHER]: idOf(OTHER) };
    const histories: Record<string, unknown> = { [TAB]: stored(keyAt(SUB, ids[TAB]!))!.history, [OTHER]: stored(keyAt(TOP, ids[OTHER]!))!.history };
    const probeOf = (path: string) => probes.find((s) => s.param("path") === path)!;
    const turns: Array<{ keys: string[] }> = [];
    probeOf(to(SUB)).deliver(hello(), echo(pushed[TAB]!));
    turns.push({ keys: recoveryKeys() });
    await settle(p);
    probeOf(to(TOP)).deliver(hello(), echo(pushed[OTHER]!));
    turns.push({ keys: recoveryKeys() });
    const copyOf = (id: string, path: string) => {
      const v = stored(keyAt(path, ids[id]!));
      return v === null ? null : { part: v.part, sameHistory: v.history === histories[id], gen: v.gen };
    };

    expect({
      turns,
      paths: [p.harness.readTab(TAB)!.path, p.harness.readTab(OTHER)!.path],
      copies: [copyOf(TAB, to(SUB)), copyOf(OTHER, to(TOP))],
      distinct: histories[TAB] !== histories[OTHER],
    }).toEqual({
      turns: [
        { keys: [keyAt(to(SUB), ids[TAB]!), keyAt(TOP, ids[OTHER]!)].sort() },
        { keys: [keyAt(to(SUB), ids[TAB]!), keyAt(to(TOP), ids[OTHER]!)].sort() },
      ],
      paths: [to(SUB), to(TOP)],
      copies: [{ part: to(SUB), sameHistory: true, gen: 2 }, { part: to(TOP), sameHistory: true, gen: 2 }],
      distinct: true,
    });
  });

  test("over the sync route: each tab looks its document up and probes its own new path attach-only, and stores its own copy at its own new key, in its own history, as its probe is answered", async () => {
    const p = await openPage(manager, "a", { sync: true });
    const transport = await import("../api/transport");
    transport.setSocketFactory((url) => {
      if (new URL(url).pathname.endsWith("/api/doc/ws")) throw new Error("no sockets here");
      return new p.sync!.DocSocket(url) as unknown as WebSocket;
    });
    const calls: { body: Record<string, unknown>; answer: (frames: unknown[]) => void }[] = [];
    vi.spyOn(p.client.api, "docSync").mockImplementation((body) =>
      new Promise((resolve) => calls.push({ body: body as Record<string, unknown>, answer: (frames) => resolve({ status: 200, body: { frames } }) })));
    /// The newest exchange posted for `path`.
    const lastAt = (path: string) => calls.filter((c) => c.body.path === path).at(-1) ?? expect.fail(`no exchange for ${path}`);
    const answer = async (path: string, ...frames: unknown[]) => {
      lastAt(path).answer([hello(), ...frames]);
      await settle(p);
    };
    const disk = diskState();
    const blank = { content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" as const };
    p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: SUB, ...blank }), p.harness.fileTab({ id: OTHER, path: TOP, ...blank })]);
    await settle(p);
    vi.spyOn(p.client.api, "readStream").mockImplementation(async (path: string) => ({ ...fileAnswer(DISK), path }));
    const to = (path: string) => path.replace("notes/dir/", "notes/dir2/");
    const pushed: Record<string, PushFrame> = {};
    for (const [id, path] of [[TAB, SUB], [OTHER, TOP]] as const) {
      await p.tabs.reloadTabFromDisk(id);
      await settle(p);
      await answer(path, resume(1, L1), ...disk);
    }
    for (const [id, path] of [[TAB, SUB], [OTHER, TOP]] as const) {
      expect(p.tabs.setTabContentByPerson(p.harness.readTab(id)!, `${DISK}${id}\n`)).toBe("applied");
      await settle(p);
      pushed[id] = lastAt(path).body.push as PushFrame;
      await answer(path, resume(1, L1), ...disk, moved(path, to(path), false));
      expect(p.tabs.setTabContentByPerson(p.harness.readTab(id)!, `${DISK}${id}\nmore\n`)).toBe("applied");
      await settle(p);
    }
    const from = calls.length;
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    await settle(p);
    for (const path of [SUB, TOP]) await answer(path, moved(path, to(path), true));
    const follow = Object.fromEntries(calls.slice(from).map((c) => [c.body.path, { epoch: c.body.epoch, version: c.body.version, push: c.body.push, flush: c.body.flush }]));
    const lifetimeOf = (id: string) => p.harness.readTab(id)!.tabLifetimeId;
    const idOf = (id: string) => p.copies.copyFieldsOf(lifetimeOf(id)).copyId!;
    const ids: Record<string, string> = { [TAB]: idOf(TAB), [OTHER]: idOf(OTHER) };
    const histories: Record<string, unknown> = { [TAB]: stored(keyAt(SUB, ids[TAB]!))!.history, [OTHER]: stored(keyAt(TOP, ids[OTHER]!))!.history };
    const steps: Array<{ keys: string[] }> = [];
    await answer(to(SUB), echo(pushed[TAB]!), ...disk);
    steps.push({ keys: recoveryKeys() });
    await answer(to(TOP), echo(pushed[OTHER]!), ...disk);
    steps.push({ keys: recoveryKeys() });
    const copyOf = (id: string, path: string) => {
      const v = stored(keyAt(path, ids[id]!));
      return v === null ? null : { part: v.part, sameHistory: v.history === histories[id], gen: v.gen };
    };

    expect({
      follow,
      steps,
      paths: [p.harness.readTab(TAB)!.path, p.harness.readTab(OTHER)!.path],
      copies: [copyOf(TAB, to(SUB)), copyOf(OTHER, to(TOP))],
      distinct: histories[TAB] !== histories[OTHER],
    }).toEqual({
      follow: Object.fromEntries([SUB, TOP, to(SUB), to(TOP)].map((path) => [path, { epoch: L1, version: 1, push: undefined, flush: undefined }])),
      steps: [
        { keys: [keyAt(to(SUB), ids[TAB]!), keyAt(TOP, ids[OTHER]!)].sort() },
        { keys: [keyAt(to(SUB), ids[TAB]!), keyAt(to(TOP), ids[OTHER]!)].sort() },
      ],
      paths: [to(SUB), to(TOP)],
      copies: [{ part: to(SUB), sameHistory: true, gen: 2 }, { part: to(TOP), sameHistory: true, gen: 2 }],
      distinct: true,
    });
  });
});

describe("controls", () => {
  // The move's store writes only for a tab that needs a copy, as every store does: a load the probe's answer leaves clean keeps none, at either path.
  test("a load the move leaves clean keeps no copy at either path", async () => {
    const t = await probing(B, true);
    const had = present(t.old);
    const watch = watchStorage(manager);
    t.probe.deliver(hello(), echo(t.pushed));
    await settle(t.p);
    vi.advanceTimersByTime(1_000);
    await settle(t.p);

    expect({ had, path: tabOf(t.p).path, keys: recoveryKeys(), sets: watch.ops.filter((o) => o.op === "set").length }).toEqual({
      had: true, path: B, keys: [], sets: 0,
    });
  });

  // A snapshot the move commits on is stored once, as before: at the new key, in the commit's turn.
  test("a gap at the new path is stored once in the turn, at the new key", async () => {
    const t = await probing();
    const watch = watchStorage(manager);
    t.probe.deliver(hello(), snapshot(`${DISK}one\n`, 2, "gap", 1, { path: B }));

    expect({ path: tabOf(t.p).path, ops: opsOf(watch, 0, { [t.old]: "old", [t.next]: "new" }), keys: recoveryKeys() }).toEqual({
      path: B, ops: ["set new", "remove old"], keys: [t.next],
    });
  });
});
