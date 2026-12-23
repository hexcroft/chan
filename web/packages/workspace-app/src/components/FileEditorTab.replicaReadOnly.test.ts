// @vitest-environment jsdom
//
// A live-synced tab that is read only (in read mode, or over a file that refuses writes): its mounted editor takes no typing, shows what a peer writes, and the tab sends nothing of its own, neither an edit nor its caret. Once the tab can be written again its editor takes typing, which goes out. The pump runs over a fake document socket behind the transport's factory.

import { EditorView } from "@codemirror/view";
import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");

import FileEditorTab from "./FileEditorTab.svelte";
import { peer } from "../__tests__/replicaPump";
import { blank, docSockets, goLive, installDocSockets, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { setNotifyHandler } from "../state/notify.svelte";
import { hubFor, resetTabDocsForTests } from "../state/tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, type FileTab } from "../state/tabs.svelte";

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Element.prototype.scrollIntoView = () => {};
Object.defineProperty(window, "matchMedia", {
  configurable: true,
  value: (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent: () => false,
  }),
});

const TAB = "read-only-tab";
const mounted: Array<Record<string, unknown>> = [];

beforeEach(() => {
  vi.useFakeTimers();
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

/// A pumped tab of "hello\n" that is read only by `how`, its body mounted and its socket live.
async function readOnlyTab(how: Partial<FileTab>): Promise<HTMLElement> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  expect(hubFor(TAB) !== undefined, "the load installed a hub").toBe(true);
  Object.assign(readTab(TAB)!, how);
  goLive();
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } }));
  await settle();
  return target;
}

function editorOf(target: HTMLElement): EditorView {
  return EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
}

/// Whether the person can type into the body's editor.
const takesTyping = (target: HTMLElement) =>
  target.querySelector(".cm-content")?.getAttribute("contenteditable") === "true" && !editorOf(target).state.readOnly;

/// What the page sent on its document sockets, by frame type, less the attach's own frames.
function sent(): string[] {
  return docSockets.flatMap((s) => s.sent.map((f) => String((f as { type?: unknown }).type))).filter((type) => type === "push" || type === "cursor");
}

describe("a read-only pumped tab", () => {
  test.each([
    ["in read mode", { readMode: true }, (t: FileTab) => { t.readMode = false; }],
    ["over a file that refuses writes", { fsWritable: false }, (t: FileTab) => { t.fsWritable = true; }],
  ] as const)("%s takes no typing, shows a peer's edit and sends neither an edit nor its caret, and types and sends once it can be written", async (_what, how, writable) => {
    const target = await readOnlyTab(how);
    docSockets[0]!.deliver(peer(6, { from: 5, insert: "!" }, 1));
    await settle();
    editorOf(target).dispatch({ selection: { anchor: 2 } });
    await vi.advanceTimersByTimeAsync(200);
    const readOnly = { typing: takesTyping(target), shown: editorOf(target).state.doc.toString(), hub: hubFor(TAB)?.text(), sent: sent() };

    writable(readTab(TAB)!);
    await settle();
    const view = editorOf(target);
    const typing = takesTyping(target);
    view.dispatch({ changes: { from: 0, insert: "X" }, selection: { anchor: 1 }, userEvent: "input.type" });
    await vi.advanceTimersByTimeAsync(200);

    expect({ readOnly, writable: { typing, shown: view.state.doc.toString(), sent: sent() } }).toEqual({
      readOnly: { typing: false, shown: "hello!\n", hub: "hello!\n", sent: [] },
      writable: { typing: true, shown: "Xhello!\n", sent: ["push", "cursor"] },
    });
  });
});
