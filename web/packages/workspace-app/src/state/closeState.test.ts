// @vitest-environment jsdom
//
// What a close reads of the page: the reasons a file tab with no live
// session may lose text, the input its editor could not read, the tokens and
// lists a scope's reading carries with the copy fields each token names, the
// proof that the copies of the tabs at risk are stored, and the per-shell
// switch that may withhold Keep apart from that proof. Every tab at risk
// needs a recovery copy.
//
// The recovery copies are installed as the app installs them, over the
// jsdom store, in a workspace window whose root has arrived; a write can be
// refused the way a full store refuses it.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { api } from "../api/client";
import { draftClientPath } from "../api/fileIdentity";
import type { WorkspaceInfo } from "../api/types";
import { fileTab, readTab, resetLayout, terminalTab } from "../__tests__/tabs";
import { installRecovery, recoveryKeys, storedCopies } from "../__tests__/recoveryStorage";
import {
  atRisk,
  currentKeepPlatform,
  keepPolicy,
  readClose,
  riskReasons,
  setKeepPolicyForTests,
  type KeepPlatform,
} from "./closeState.svelte";
import {
  bumpLocalEdit,
  commitDiscard,
  documentEditRevision,
  needsCopy,
  noteInputHold,
  prepareDiscard,
  registerCloseBarrier,
  storeCopyNow,
  type VerifiedTarget,
} from "./recoveryCopies.svelte";
import {
  forgetFileChecksForTests,
  layout,
  registerPendingEditFlush,
  saveTab,
  scheduleMissingFileCheck,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

const forgets: Array<() => void> = [];
let writeFault: ((key: string) => boolean) | null = null;

beforeEach(() => {
  workspace.info = { root: "/ws" } as unknown as WorkspaceInfo;
  const realSet = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (writeFault?.(key)) throw new DOMException("full", "QuotaExceededError");
    realSet.call(this, key, value);
  });
});

afterEach(() => {
  for (const forget of forgets.splice(0).reverse()) forget();
  writeFault = null;
  setKeepPolicyForTests(null);
  vi.restoreAllMocks();
  resetLayout([]);
  flushSync();
  forgetFileChecksForTests();
  workspace.info = null;
  for (const key of recoveryKeys()) localStorage.removeItem(key);
});

/// Installs the recovery copies as the app root does.
function install(): void {
  forgets.push(installRecovery());
}

/// Puts `tabs` in one pane and lets the registry start their lifetimes;
/// returns them as the layout holds them.
function open(...tabs: FileTab[]): FileTab[] {
  resetLayout(tabs);
  flushSync();
  return tabs.map((t) => readTab(t.id)!);
}

/// What the close reads of `tab`, with whether the registry keeps its copy.
function reading(tab: FileTab) {
  return { atRisk: atRisk(tab), reasons: riskReasons(tab), needsCopy: needsCopy(tab) };
}

/// A mounted editor for `tabId` whose hold reads all of its input while
/// `unread.now` is false; it sends nothing.
function editorOf(tabId: string): { now: boolean } {
  const unread = { now: true };
  forgets.push(registerPendingEditFlush(tabId, { send: () => {}, hold: () => unread.now }));
  return unread;
}

const DRAFT = draftClientPath({ path: "untitled/draft.md", draft_id: "v1:gone" });

describe("what puts a tab with no live session at risk", () => {
  test.each<[string, Partial<FileTab>, string[]]>([
    ["text other than its saved text", { content: "typed", saved: "base" }, ["unsaved-text"]],
    ["its unsaved mark over its saved text", { unresolvedLiveSave: true }, ["unsaved-mark"]],
    ["a missing file's text", { fileMissing: { path: "notes/a.md", fragment: null } }, ["missing-file"]],
    [
      "a gone draft's text",
      { path: DRAFT, content: "my draft", saved: "my draft", fileMissing: { path: DRAFT, fragment: null } },
      ["gone-draft"],
    ],
    ["a failed save over unsaved text", { content: "typed", saved: "base", saveError: "the file could not be written" }, [
      "unsaved-text",
      "save",
    ]],
    ["a first-attach question it shows", { doc: { state: "attached", peers: 0, firstAttachChoice: true } }, ["first-attach"]],
    ["a push of its text in doubt", { unresolvedLivePush: true }, ["unresolved-push"]],
  ])("%s keeps it at risk, and its copy needed", (_name, partial, reasons) => {
    install();
    const [tab] = open(fileTab({ id: "t", ...partial }));
    expect(reading(tab!)).toEqual({ atRisk: true, reasons, needsCopy: true });
  });

  test("a check of whether its file is there that has not answered keeps it at risk", () => {
    install();
    const [tab] = open(fileTab({ id: "t" }));
    scheduleMissingFileCheck(tab!.id, tab!.path);
    expect(reading(tab!)).toEqual({ atRisk: true, reasons: ["unchecked-file"], needsCopy: true });
  });

  test("a classic save that runs keeps it at risk though its text is back at its saved text", async () => {
    install();
    const [tab] = open(fileTab({ id: "t", mode: "source", content: "typed", saved: "base", savedMtimeNs: "100000000000" }));
    let answer: (taken: Awaited<ReturnType<typeof api.write>>) => void = () => {};
    vi.spyOn(api, "write").mockImplementation(() => new Promise((resolve) => (answer = resolve)));
    const saving = saveTab(tab!);
    tab!.content = "base";
    const during = reading(tab!);
    answer({ mtime: 200, mtime_ns: "200000000000" });
    await saving;
    expect(during).toEqual({ atRisk: true, reasons: ["save"], needsCopy: true });
  });

  test("a clean tab, one whose save error lingers over its saved text, and one whose text has not arrived are not at risk", () => {
    install();
    const [clean, lingering, loading] = open(
      fileTab({ id: "clean" }),
      fileTab({ id: "lingering", saveError: "the file could not be written" }),
      fileTab({ id: "loading", loading: true, content: "", saved: undefined as unknown as string }),
    );
    const none = { atRisk: false, reasons: [], needsCopy: false };
    expect({ clean: reading(clean!), lingering: reading(lingering!), loading: reading(loading!) }).toEqual({
      clean: none,
      lingering: none,
      loading: none,
    });
  });
});

describe("input an editor could not read", () => {
  test("keeps a clean tab at risk until a hold reads all of it", () => {
    install();
    const [tab] = open(fileTab({ id: "t" }));
    noteInputHold(tab!.id, true);
    const held = reading(tab!);
    noteInputHold(tab!.id, false);
    expect({ held, read: reading(tab!) }).toEqual({
      held: { atRisk: true, reasons: ["input"], needsCopy: true },
      read: { atRisk: false, reasons: [], needsCopy: false },
    });
  });

  test("is named beside the tab's other reasons where the copy status shows it", () => {
    install();
    const [tab] = open(fileTab({ id: "t", content: "typed", saved: "base" }));
    editorOf(tab!.id);
    noteInputHold(tab!.id, true);
    expect(reading(tab!)).toEqual({ atRisk: true, reasons: ["unsaved-text", "input"], needsCopy: true });
  });

  test("is named, alone or beside the tab's other reasons, where storage refused its copy and the status names the refusal, until a hold reads it", () => {
    install();
    const [clean, typed] = open(
      fileTab({ id: "clean", path: "notes/clean.md" }),
      fileTab({ id: "typed", path: "notes/typed.md", content: "typed", saved: "base" }),
    );
    const unread = [editorOf(clean!.id), editorOf(typed!.id)];
    writeFault = (key) => key.startsWith("chan:recovery:");
    noteInputHold(clean!.id, true);
    noteInputHold(typed!.id, true);
    const failures = [storeCopyNow(clean!.tabLifetimeId).failure, storeCopyNow(typed!.tabLifetimeId).failure];
    const held = { clean: reading(clean!), typed: reading(typed!) };
    for (const editor of unread) editor.now = false;
    noteInputHold(clean!.id, false);
    noteInputHold(typed!.id, false);
    expect({ failures, held, read: { clean: reading(clean!), typed: reading(typed!) } }).toEqual({
      failures: ["quota", "quota"],
      held: {
        clean: { atRisk: true, reasons: ["input"], needsCopy: true },
        typed: { atRisk: true, reasons: ["unsaved-text", "input"], needsCopy: true },
      },
      read: {
        clean: { atRisk: false, reasons: [], needsCopy: false },
        typed: { atRisk: true, reasons: ["unsaved-text"], needsCopy: true },
      },
    });
  });

  test("is named, alone or beside the tab's other reasons, for a tab whose lifetime has not started here, until a hold reads it", () => {
    const [clean, typed] = open(fileTab({ id: "clean" }), fileTab({ id: "typed", content: "typed", saved: "base" }));
    noteInputHold(clean!.id, true);
    noteInputHold(typed!.id, true);
    const held = { clean: reading(clean!), typed: reading(typed!) };
    noteInputHold(clean!.id, false);
    noteInputHold(typed!.id, false);
    expect({ held, read: { clean: reading(clean!), typed: reading(typed!) } }).toEqual({
      held: {
        clean: { atRisk: true, reasons: ["input"], needsCopy: true },
        typed: { atRisk: true, reasons: ["unsaved-text", "input"], needsCopy: true },
      },
      read: {
        clean: { atRisk: false, reasons: [], needsCopy: false },
        typed: { atRisk: true, reasons: ["unsaved-text"], needsCopy: true },
      },
    });
  });
});

/// Two panes side by side, the first with both sides, and a pane the splits
/// do not reach. Lifetimes are named so that their sorted order is not the
/// layout's.
function splitLayout(): void {
  resetLayout([]);
  const first: LeafNode = {
    kind: "leaf",
    id: "pane-first",
    tabs: [
      fileTab({ id: "a1", tabLifetimeId: "l-d", path: "notes/a1.md" }),
      terminalTab({ id: "term" }),
      fileTab({ id: "a2", tabLifetimeId: "l-b", path: "notes/a2.md", content: "typed", saved: "base" }),
    ],
    activeTabId: "a1",
    bTabs: [fileTab({ id: "ab", tabLifetimeId: "l-e", path: "notes/ab.md", unresolvedLivePush: true })],
    bActiveTabId: "ab",
  };
  const second: LeafNode = {
    kind: "leaf",
    id: "pane-second",
    tabs: [fileTab({ id: "b1", tabLifetimeId: "l-a", path: "notes/b1.md" })],
    activeTabId: "b1",
  };
  const stray: LeafNode = {
    kind: "leaf",
    id: "pane-stray",
    tabs: [fileTab({ id: "s1", tabLifetimeId: "l-c", path: "notes/s1.md", content: "typed", saved: "base" })],
    activeTabId: "s1",
  };
  layout.nodes = {
    "pane-stray": stray,
    "pane-second": second,
    root: { kind: "split", id: "root", direction: "row", a: "pane-first", b: "pane-second", ratio: 0.5 },
    "pane-first": first,
  };
  layout.rootId = "root";
  layout.activePaneId = "pane-first";
  flushSync();
}

describe("the reading of a scope", () => {
  test("a window's reading holds a token for every open file tab in layout order, with needsCopy exactly where a tab is at risk", () => {
    install();
    splitLayout();
    bumpLocalEdit("l-b");
    bumpLocalEdit("l-b");
    bumpLocalEdit("l-a");
    const r = readClose({ kind: "page" });
    // Every lifetime has started and none has written a copy yet.
    const token = (tabId: string, tabLifetimeId: string, localEditRevision: number, needs: boolean) => ({
      tabId,
      tabLifetimeId,
      localEditRevision,
      needsCopy: needs,
      copyId: expect.any(String),
      storageKey: null,
      revision: 0,
    });
    expect({
      documentEditRevision: r.documentEditRevision,
      tabs: r.tabs,
      atRisk: r.atRisk,
      localRevisions: r.localRevisions,
      tabNames: r.tabNames,
      unconfirmedCount: r.unconfirmedCount,
    }).toEqual({
      documentEditRevision: documentEditRevision(),
      tabs: [
        token("a1", "l-d", 0, false),
        token("a2", "l-b", 2, true),
        token("ab", "l-e", 0, true),
        token("b1", "l-a", 1, false),
        token("s1", "l-c", 0, true),
      ],
      atRisk: ["l-b", "l-c", "l-e"],
      localRevisions: [["l-a", 1], ["l-b", 2], ["l-c", 0], ["l-d", 0], ["l-e", 0]],
      tabNames: ["a2.md", "ab.md", "s1.md"],
      unconfirmedCount: 3,
    });
  });

  test("a tab's or a pane's reading holds the lifetimes it names that are open, and no other tab", () => {
    install();
    splitLayout();
    const r = readClose({ kind: "lifetimes", lifetimes: ["l-a", "l-b", "l-gone"] });
    expect({
      tabs: r.tabs.map((t) => [t.tabId, t.needsCopy]),
      atRisk: r.atRisk,
      localRevisions: r.localRevisions.map(([lifetime]) => lifetime),
      tabNames: r.tabNames,
      unconfirmedCount: r.unconfirmedCount,
    }).toEqual({
      tabs: [["a2", true], ["b1", false]],
      atRisk: ["l-b"],
      localRevisions: ["l-a", "l-b"],
      tabNames: ["a2.md"],
      unconfirmedCount: 1,
    });
  });

  test("an unrelated tab's refused copy neither withholds Keep from a scope that leaves it out nor adds its reason", () => {
    install();
    const [kept, refused] = open(
      fileTab({ id: "kept", path: "notes/kept.md", content: "typed", saved: "base" }),
      fileTab({ id: "refused", path: "notes/refused.md", content: "typed", saved: "base" }),
    );
    writeFault = (key) => key.includes("refused");
    storeCopyNow(kept!.tabLifetimeId);
    storeCopyNow(refused!.tabLifetimeId);
    const tabScope = readClose({ kind: "lifetimes", lifetimes: [kept!.tabLifetimeId] });
    const window = readClose({ kind: "page" });
    const proofOf = (r: ReturnType<typeof readClose>) => ({
      proof: r.proof,
      allCopiesStored: r.allCopiesStored,
      proofFailures: r.proofFailures,
      copyFailureReasons: r.copyFailureReasons,
    });
    expect({ tab: proofOf(tabScope), window: proofOf(window) }).toEqual({
      tab: { proof: true, allCopiesStored: true, proofFailures: [], copyFailureReasons: [] },
      window: {
        proof: false,
        allCopiesStored: false,
        proofFailures: [{ lifetime: refused!.tabLifetimeId, failure: "quota" }],
        copyFailureReasons: ["quota"],
      },
    });
  });
});

describe("the copy fields a token names", () => {
  /// The copy fields of the window reading's token for `lifetime`.
  function tokenFields(lifetime: string) {
    const token = readClose({ kind: "page" }).tabs.find((t) => t.tabLifetimeId === lifetime)!;
    return { copyId: token.copyId, storageKey: token.storageKey, revision: token.revision };
  }

  /// The copy id, key and generation storage holds for the latest copy of
  /// `path`.
  function storedFields(path: string) {
    const copy = storedCopies(path)[0]!;
    return { copyId: copy.id, storageKey: copy.key, revision: copy.gen };
  }

  test("a stored tab at risk names its copy id, the key its proof names and that write's generation, and follows its next write", () => {
    install();
    const [typed] = open(fileTab({ id: "typed", path: "notes/typed.md", content: "typed", saved: "base" }));
    storeCopyNow(typed!.tabLifetimeId);
    const one = storedFields("notes/typed.md");
    const tokenOne = tokenFields(typed!.tabLifetimeId);
    typed!.content = "typed more";
    storeCopyNow(typed!.tabLifetimeId);
    const two = storedFields("notes/typed.md");
    expect({ one: tokenOne, two: tokenFields(typed!.tabLifetimeId), revisions: [one.revision, two.revision] }).toEqual({
      one,
      two,
      revisions: [1, 2],
    });
  });

  test("a tab names no key before its first copy, once its text outran its copy, or while storage refuses its rewrite, and names its copy id and its latest write's generation", () => {
    install();
    const [fresh, outran, refused] = open(
      fileTab({ id: "fresh", path: "notes/fresh.md", content: "typed", saved: "base" }),
      fileTab({ id: "outran", path: "notes/outran.md", content: "typed", saved: "base" }),
      fileTab({ id: "refused", path: "notes/refused.md", content: "typed", saved: "base" }),
    );
    const unwritten = tokenFields(fresh!.tabLifetimeId);
    for (const tab of [fresh!, outran!, refused!]) storeCopyNow(tab.tabLifetimeId);
    const ids = [storedFields("notes/fresh.md"), storedFields("notes/outran.md"), storedFields("notes/refused.md")].map((f) => f.copyId);
    outran!.content = "typed past its copy";
    writeFault = (key) => key.includes("refused");
    refused!.content = "typed, then refused";
    const failure = storeCopyNow(refused!.tabLifetimeId).failure;
    expect({
      unwritten,
      outran: tokenFields(outran!.tabLifetimeId),
      refused: tokenFields(refused!.tabLifetimeId),
      failure,
    }).toEqual({
      unwritten: { copyId: ids[0], storageKey: null, revision: 0 },
      outran: { copyId: ids[1], storageKey: null, revision: 1 },
      refused: { copyId: ids[2], storageKey: null, revision: 1 },
      failure: "quota",
    });
  });

  test("a tab whose lifetime has not started here names no copy id, no key and generation 0", () => {
    const [typed] = open(fileTab({ id: "typed", content: "typed", saved: "base" }));
    expect(tokenFields(typed!.tabLifetimeId)).toEqual({ copyId: null, storageKey: null, revision: 0 });
  });

  test("a reading between a discard's read and its commit names what the discard read, and leaves the commit to go through", () => {
    install();
    const [typed] = open(fileTab({ id: "typed", path: "notes/typed.md", content: "typed", saved: "base" }));
    storeCopyNow(typed!.tabLifetimeId);
    const stored = storedFields("notes/typed.md");
    registerCloseBarrier({ frozenFor: () => ({ operationId: "op", documentId: "doc" }), covers: () => false });
    forgets.push(() => registerCloseBarrier(null));
    const targets = prepareDiscard("op", [typed!.tabLifetimeId]);
    const token = tokenFields(typed!.tabLifetimeId);
    const commit = commitDiscard("op", "doc", documentEditRevision(), targets);
    const fields = ({ copyId, storageKey, revision }: VerifiedTarget) => ({ copyId, storageKey, revision });
    expect({ token, targets: targets.map(fields), commit, keys: recoveryKeys() }).toEqual({
      token: stored,
      targets: [stored],
      commit: { aborted: null, results: [{ tabLifetimeId: typed!.tabLifetimeId, status: "success" }] },
      keys: [],
    });
  });
});

describe("the proof that the copies are stored", () => {
  /// The proof fields of a window's reading.
  function proof() {
    const r = readClose({ kind: "page" });
    return {
      proof: r.proof,
      policy: r.policy,
      allCopiesStored: r.allCopiesStored,
      proofFailures: r.proofFailures,
      copyFailureReasons: r.copyFailureReasons,
    };
  }

  test("holds where every tab at risk has its copy stored, whatever the tabs not at risk hold", () => {
    install();
    const [typed] = open(fileTab({ id: "typed", content: "typed", saved: "base" }), fileTab({ id: "clean", path: "notes/clean.md" }));
    storeCopyNow(typed!.tabLifetimeId);
    expect(proof()).toEqual({ proof: true, policy: true, allCopiesStored: true, proofFailures: [], copyFailureReasons: [] });
  });

  test("fails with \"error\" for a copy not written yet, whose status names no failure", () => {
    install();
    const [typed] = open(fileTab({ id: "typed", content: "typed", saved: "base" }));
    expect(proof()).toEqual({
      proof: false,
      policy: true,
      allCopiesStored: false,
      proofFailures: [{ lifetime: typed!.tabLifetimeId, failure: "error" }],
      copyFailureReasons: ["error"],
    });
  });

  test("fails with \"input\" while the editor holds input it could not read, though the text is stored", () => {
    install();
    const [tab] = open(fileTab({ id: "t" }));
    editorOf(tab!.id);
    noteInputHold(tab!.id, true);
    storeCopyNow(tab!.tabLifetimeId);
    expect(proof()).toEqual({
      proof: false,
      policy: true,
      allCopiesStored: false,
      proofFailures: [{ lifetime: tab!.tabLifetimeId, failure: "input" }],
      copyFailureReasons: ["input"],
    });
  });

  test("fails with each refusal storage gave, named once however many tabs it refused", () => {
    install();
    const [one, two] = open(
      fileTab({ id: "one", path: "notes/one.md", content: "typed", saved: "base" }),
      fileTab({ id: "two", path: "notes/two.md", content: "typed", saved: "base" }),
    );
    writeFault = (key) => key.startsWith("chan:recovery:");
    storeCopyNow(one!.tabLifetimeId);
    storeCopyNow(two!.tabLifetimeId);
    expect(proof()).toEqual({
      proof: false,
      policy: true,
      allCopiesStored: false,
      proofFailures: [
        { lifetime: one!.tabLifetimeId, failure: "quota" },
        { lifetime: two!.tabLifetimeId, failure: "quota" },
      ],
      copyFailureReasons: ["quota"],
    });
  });

  test("a shell that withholds Keep reads no copy stored and claims no failure where the proof holds, and keeps a real failure", () => {
    install();
    const [typed, other] = open(
      fileTab({ id: "typed", path: "notes/typed.md", content: "typed", saved: "base" }),
      fileTab({ id: "other", path: "notes/other.md", content: "typed", saved: "base" }),
    );
    storeCopyNow(typed!.tabLifetimeId);
    storeCopyNow(other!.tabLifetimeId);
    setKeepPolicyForTests({ browser: false });
    const withheld = proof();
    writeFault = (key) => key.includes("other");
    other!.content = "typed more";
    storeCopyNow(other!.tabLifetimeId);
    expect({ withheld, failed: proof() }).toEqual({
      withheld: { proof: true, policy: false, allCopiesStored: false, proofFailures: [], copyFailureReasons: [] },
      failed: {
        proof: false,
        policy: false,
        allCopiesStored: false,
        proofFailures: [{ lifetime: other!.tabLifetimeId, failure: "quota" }],
        copyFailureReasons: ["quota"],
      },
    });
  });
});

const PLATFORMS: KeepPlatform[] = ["browser", "desktop-macos", "desktop-windows", "desktop-linux", "mobile-ios", "mobile-android"];

/// Runs the page as the shell `ua` (and `platform` with `touch` points)
/// names, inside the Tauri runtime when `tauri`.
function asShell(tauri: boolean, ua: string, platform = "", touch = 0): void {
  if (tauri) Object.defineProperty(window, "__TAURI_INTERNALS__", { configurable: true, value: {} });
  Object.defineProperty(navigator, "userAgent", { configurable: true, value: ua });
  Object.defineProperty(navigator, "platform", { configurable: true, value: platform });
  Object.defineProperty(navigator, "maxTouchPoints", { configurable: true, value: touch });
  forgets.push(() => {
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    for (const key of ["userAgent", "platform", "maxTouchPoints"]) delete (navigator as unknown as Record<string, unknown>)[key];
  });
}

const MAC = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const WINDOWS = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Edg/130.0";
const LINUX = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const IPHONE = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const ANDROID = "Mozilla/5.0 (Linux; Android 15; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko)";

describe("the keep policy", () => {
  test("every shell offers Keep", () => {
    expect(PLATFORMS.map((p) => [p, keepPolicy(p)])).toEqual(PLATFORMS.map((p) => [p, true]));
  });

  test.each<[string, boolean, string, string, number, KeepPlatform]>([
    ["a browser", false, MAC, "MacIntel", 0, "browser"],
    ["the desktop on macOS", true, MAC, "MacIntel", 0, "desktop-macos"],
    ["the desktop on Windows", true, WINDOWS, "Win32", 0, "desktop-windows"],
    ["the desktop on Linux", true, LINUX, "Linux x86_64", 0, "desktop-linux"],
    ["the phone app on an iPhone", true, IPHONE, "iPhone", 5, "mobile-ios"],
    ["the phone app on an iPad that reports a desktop agent", true, MAC, "MacIntel", 5, "mobile-ios"],
    ["the phone app on Android", true, ANDROID, "Linux armv8l", 5, "mobile-android"],
  ])("%s reads as its own shell", (_name, tauri, ua, platform, touch, shell) => {
    asShell(tauri, ua, platform, touch);
    expect(currentKeepPlatform()).toBe(shell);
  });

  test("a table that withholds Keep on one shell withholds it there alone", () => {
    install();
    const [typed] = open(fileTab({ id: "typed", content: "typed", saved: "base" }));
    storeCopyNow(typed!.tabLifetimeId);
    setKeepPolicyForTests({ "desktop-macos": false });
    asShell(true, MAC, "MacIntel");
    const mac = readClose({ kind: "page" });
    Object.defineProperty(navigator, "userAgent", { configurable: true, value: LINUX });
    const linux = readClose({ kind: "page" });
    expect({
      table: PLATFORMS.filter((p) => !keepPolicy(p)),
      mac: [mac.proof, mac.policy, mac.allCopiesStored, mac.copyFailureReasons],
      linux: [linux.proof, linux.policy, linux.allCopiesStored, linux.copyFailureReasons],
    }).toEqual({
      table: ["desktop-macos"],
      mac: [true, false, false, []],
      linux: [true, true, true, []],
    });
  });
});
