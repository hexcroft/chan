// @vitest-environment jsdom
//
// The person's choice of a whole text for a tab, as a recovery copy's Restore makes it, in a page with Web Locks. A pumped tab takes it as one built update under its allocator, with its line ends made LF, and counts it as the person's edit; while its allocator's lock is pending no number can be given, so it is refused and nothing changes. A classic hub and a tab with no hub take it as the person's write of the tab's text, as they always have.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads. The page's callback of a granted request whose name `late.names` matches is held back until `late.until` settles.
const { late } = await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  const inner = manager.client("this-window");
  const late: { names: (name: string) => boolean; until: Promise<void> } = { names: () => false, until: Promise.resolve() };
  type Granted = (lock: Lock | null) => unknown;
  const request = ((name: string, a: LockOptions | Granted, b?: Granted) => {
    const options = typeof a === "function" ? {} : a;
    const callback = (typeof a === "function" ? a : b!) as Granted;
    const until = late.names(name) ? late.until : null;
    const run: Granted = until === null ? callback : (lock) => (lock === null ? callback(lock) : until.then(() => callback(lock)));
    return inner.request(name, options, run as LockGrantedCallback<unknown>);
  }) as LockManager["request"];
  Object.defineProperty(globalThis.navigator, "locks", { value: { request, query: inner.query }, configurable: true });
  return { late };
});

vi.mock("./caretIndex");

import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";
import "./docSyncReplica.svelte";
import { blank, goLive, installDocSockets, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { installRecoveryCopies, localEditRevision } from "./recoveryCopies.svelte";
import { queueOf } from "./replica/replica";
import { hubFor, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, keepTabText } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "kept-tab";

let stop: () => void = () => {};
let releaseGrants: () => void = () => {};

beforeEach(() => {
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  workspace.info = { root: "/w", label: "w" } as never;
  late.names = () => false;
  late.until = Promise.resolve();
  installDocSockets();
  stop = installRecoveryCopies();
});

afterEach(async () => {
  releaseGrants();
  releaseGrants = () => {};
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  await turns();
}

/// Holds back the page's callback of every copy-lock grant until the returned call.
function holdCopyGrants(): () => void {
  let resolve = () => {};
  late.until = new Promise<void>((r) => (resolve = r));
  late.names = (name) => name.startsWith("chan:copy:");
  return resolve;
}

/// What `write` answered, or what it threw: a write that throws keeps nothing and answers nothing.
function answerOf(write: () => string): string {
  try {
    return write();
  } catch (err) {
    return `threw: ${err instanceof Error ? err.message : String(err)}`;
  }
}

/// The hub's queue as client (true: the allocator), number and whether each update is built.
function queued(): Array<[boolean, number, boolean]> {
  const r = hubFor(TAB)!.replica();
  return queueOf(r).map((u) => [u.client === r.clientId, u.seq, u.built]);
}

describe("keeping a whole text in a tab", () => {
  test("a pumped tab takes it as one built update under its allocator, with LF line ends, counted as the person's edit", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    await settle();
    goLive();
    await settle();
    const lifetime = readTab(TAB)!.tabLifetimeId;
    const edits = localEditRevision(lifetime);

    const answered = answerOf(() => keepTabText(readTab(TAB)!, "restored\r\ntext\n"));
    await settle();

    expect({
      answered,
      queue: queued(),
      text: hubFor(TAB)!.text(),
      content: readTab(TAB)!.content,
      edits: localEditRevision(lifetime) - edits,
      pushed: lastDocSocket().pushes().map((p) => p.updates.length),
    }).toEqual({ answered: "applied", queue: [[true, 1, true]], text: "restored\ntext\n", content: "restored\ntext\n", edits: 1, pushed: [1] });
  });

  test("a pumped tab whose allocator's lock is still pending refuses it, and nothing changes", async () => {
    releaseGrants = holdCopyGrants();
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    await settle();
    const lifetime = readTab(TAB)!.tabLifetimeId;
    const edits = localEditRevision(lifetime);
    const before = hubFor(TAB)!.replica();

    const answered = answerOf(() => keepTabText(readTab(TAB)!, "restored\n"));
    await settle();
    const r = hubFor(TAB)!.replica();

    expect({
      answered,
      replica: r === before,
      held: r.heldInput,
      text: hubFor(TAB)!.text(),
      content: readTab(TAB)!.content,
      edits: localEditRevision(lifetime) - edits,
    }).toEqual({ answered: "refused", replica: true, held: null, text: "hello\n", content: "hello\n", edits: 0 });
  });

  // A guard: a hub no pump holds takes the person's write as it always has, typed.
  test("a classic hub takes it as the person's typed write", async () => {
    localStorage.removeItem("chan.replica.sync");
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");

    const answered = keepTabText(readTab(TAB)!, "restored\r\n");

    expect({ answered, queue: queued(), content: readTab(TAB)!.content }).toEqual({ answered: "applied", queue: [[true, 1, false]], content: "restored\n" });
  });

  // A guard: a tab with no hub takes the text as it is.
  test("a tab with no hub takes the text as it is", async () => {
    localStorage.clear();
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");

    const answered = keepTabText(readTab(TAB)!, "restored\r\n");

    expect({ answered, hub: hubFor(TAB), content: readTab(TAB)!.content }).toEqual({ answered: "applied", hub: undefined, content: "restored\r\n" });
  });
});
