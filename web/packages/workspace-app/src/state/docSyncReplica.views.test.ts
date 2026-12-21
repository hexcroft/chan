// @vitest-environment jsdom
//
// A pumped hub keeps one writer while the editors over it come and go. With
// a push out, a remount, a switch between Source and Wysiwyg, a move that
// puts a copy of the tab in the layout and a Hybrid Nav step each leave the
// hub, its pump, its socket and its queue as they were. A peer's edit on the
// same line then reaches the server before the push, which the server calls
// stale: the push goes again under its own number and settles once, and
// every editor and the tab show the server's text. Where the editor stays,
// its undo takes back the person's edit and leaves the peer's.

import { undo } from "@codemirror/commands";
import { EditorView } from "@codemirror/view";
import { flushSync, mount, tick, unmount, type Component } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { peer, pushStale } from "../__tests__/replicaPump";
import { blank, docSockets, goLive, installDocSockets, land, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { installEditorDom } from "../__tests__/wysiwyg";
import { setSocketFactory } from "../api/transport";
import Source from "../editor/Source.svelte";
import Wysiwyg from "../editor/Wysiwyg.svelte";
import type { Mirror } from "./replica/mirror";
import { queueOf } from "./replica/replica";
import { pumpFor, replicaReading, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  commitPaneMode,
  enterPaneMode,
  moveTab,
  splitPane,
  toggleActiveFileTabMode,
} from "./tabs.svelte";

installEditorDom();

const TAB = "pumped-tab";
const PANE = "pane-test";
/// The file's text at version 1, the person's edit inside its line, and the
/// peer's at the line's start.
const TEXT = "hello\n";
const TYPED = "helloX\n";
const MERGED = "PhelloX\n";

type Editor = Record<string, unknown>;
type EditorComponent = Component<Record<string, unknown>, Editor>;
const SOURCE = Source as unknown as EditorComponent;
const WYSIWYG = Wysiwyg as unknown as EditorComponent;

let mounted: Editor[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  installDocSockets();
});

afterEach(async () => {
  for (const editor of mounted.splice(0)) unmount(editor);
  document.body.innerHTML = "";
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

function hubOf(): Mirror {
  const doc = tabDocFor(TAB);
  if (doc === undefined || doc === "legacy") throw new Error(`the tab holds no hub: ${String(doc)}`);
  return doc;
}

/// An editor over the hub as the tab's body mounts one: seeded once from the
/// hub's text, which the hub's extension then keeps.
async function mountEditor(component: EditorComponent): Promise<EditorView> {
  const hub = hubOf();
  const target = document.createElement("div");
  document.body.append(target);
  const editor = mount(component, {
    target,
    props: { value: hub.text(), valueSync: false, autoFocus: false, path: readTab(TAB)!.path, extraExtensions: [hub.extension()] },
  });
  mounted.push(editor);
  for (let i = 0; i < 20 && !target.querySelector(".cm-content"); i += 1) await tick();
  flushSync();
  return EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
}

function unmountEditors(): void {
  for (const editor of mounted.splice(0)) unmount(editor);
  flushSync();
}

/// A live pumped tab with one editor of `component`, the person's edit
/// typed into it and pushed, its answer not yet come.
async function pushOut(component: EditorComponent, mode: "source" | "wysiwyg") {
  resetLayout([blank(TAB, undefined, { mode })]);
  await load(TAB, TEXT);
  goLive();
  const view = await mountEditor(component);
  view.dispatch({ changes: { from: 5, insert: "X" }, userEvent: "input.type" });
  await turns();
  const hub = hubOf();
  const s = lastDocSocket();
  expect({ pushes: s.pushes().map((p) => p.updates.map((u) => u.seq)), text: hub.text() }).toEqual({ pushes: [[1]], text: TYPED });
  return { view, hub, pump: pumpFor(TAB), client: hub.replica().clientId, socket: s };
}

/// The peer's edit, committed at version 1 before the push, which the
/// server then calls stale at version 2; the push goes again and lands.
async function peerThenLand(): Promise<void> {
  const s = lastDocSocket();
  s.deliver(peer(TEXT.length, { from: 0, insert: "P" }, 1), pushStale(2));
  await turns();
  land(s);
  await turns();
}

/// What must hold once the push landed: one hub, one pump, one socket and
/// one client from the first load, the push sent under seq 1 only, first at
/// version 1 and again at 2, nothing queued or asked, and the server's text
/// in every editor and the tab.
function settledOnce(before: { hub: Mirror; pump: unknown; client: string }) {
  const hub = hubOf();
  const s = lastDocSocket();
  return {
    sameHub: hub === before.hub,
    samePump: pumpFor(TAB) === before.pump,
    sockets: docSockets.length,
    clients: s.pushes().flatMap((p) => p.updates.map((u) => u.clientID === before.client)),
    seqs: s.pushes().map((p) => p.updates.map((u) => u.seq)),
    versions: s.pushes().map((p) => p.version),
    queue: queueOf(hub.replica()).length,
    question: hub.replica().question,
    status: replicaReading(TAB)?.status,
    text: hub.text(),
    views: hub.views().map((v) => v.state.doc.toString()),
    content: readTab(TAB)!.content,
  };
}

const SETTLED_ONCE = {
  sameHub: true,
  samePump: true,
  sockets: 1,
  clients: [true, true],
  seqs: [[1], [1]],
  versions: [1, 2],
  queue: 0,
  question: null,
  status: "saved",
  text: MERGED,
  views: [MERGED],
  content: MERGED,
};

describe("an editor that goes while a push is out", () => {
  const steps = [
    ["a remount of Source", SOURCE, "source", async () => {
      unmountEditors();
      await mountEditor(SOURCE);
    }],
    ["a remount of Wysiwyg", WYSIWYG, "wysiwyg", async () => {
      unmountEditors();
      await mountEditor(WYSIWYG);
    }],
    ["a switch from Source to Wysiwyg", SOURCE, "source", async () => {
      toggleActiveFileTabMode();
      unmountEditors();
      await mountEditor(WYSIWYG);
    }],
    ["a switch from Wysiwyg to Source", WYSIWYG, "wysiwyg", async () => {
      toggleActiveFileTabMode();
      unmountEditors();
      await mountEditor(SOURCE);
    }],
  ] as const;

  test.each(steps)("%s: the push settles once, the text stays in every editor, and no second writer appears", async (_name, first, mode, step) => {
    const before = await pushOut(first, mode);

    await step();
    await turns();
    const between = { text: hubOf().text(), views: hubOf().views().length, queue: queueOf(hubOf().replica()).map((u) => u.seq) };
    await peerThenLand();

    expect({ between, after: settledOnce(before) }).toEqual({
      between: { text: TYPED, views: 1, queue: [1] },
      after: SETTLED_ONCE,
    });
  });
});

describe("an editor that stays while the layout puts the tab elsewhere, with a push out", () => {
  /// Each step, and whether the layout holds a copy of the tab after it.
  const steps = [
    ["a move to another pane, which puts a copy of the tab in the layout", true, async () => {
      const other = splitPane(PANE, "row", "after", false)!;
      await turns();
      moveTab(PANE, TAB, other);
    }],
    ["a Hybrid Nav step", false, async () => {
      enterPaneMode();
      await turns();
      commitPaneMode();
    }],
  ] as const;

  test.each(steps)("%s: the push settles once, no second writer appears, and undo takes back the person's edit alone", async (_name, copied, step) => {
    const before = await pushOut(SOURCE, "source");
    const tabBefore = readTab(TAB);

    await step();
    await turns();
    const between = { text: hubOf().text(), content: readTab(TAB)!.content, queue: queueOf(hubOf().replica()).map((u) => u.seq) };
    await peerThenLand();
    const after = settledOnce(before);
    const undone = undo(before.view);
    await turns();

    expect({
      between,
      after,
      copy: readTab(TAB) !== tabBefore,
      undo: { undone, text: hubOf().text(), view: before.view.state.doc.toString(), content: readTab(TAB)!.content },
    }).toEqual({
      between: { text: TYPED, content: TYPED, queue: [1] },
      after: SETTLED_ONCE,
      copy: copied,
      undo: { undone: true, text: "Phello\n", view: "Phello\n", content: "Phello\n" },
    });
  });
});
