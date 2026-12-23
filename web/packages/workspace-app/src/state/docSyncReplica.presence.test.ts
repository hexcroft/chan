// @vitest-environment jsdom
//
// Where a pumped tab keeps its peers' carets while its text changes. A caret the live socket relayed is kept in the text's offsets through every change of the text, whoever made it and with an editor mounted or none: the person's write, a peer's edit, and input an editor had not read when the frame came. An editor that takes the caret later shows it where the text moved it, as an editor that showed it all along does, and what the socket says of a caret after a change stands as said. The pump runs over a fake document socket behind the transport's factory.

import { ChangeSet, type ChangeSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { flushSync, mount, tick, unmount, type Component } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import { hello, peer, snapshot } from "../__tests__/replicaPump";
import { blank, goLive, installDocSockets, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { installEditorDom } from "../__tests__/wysiwyg";
import { setSocketFactory } from "../api/transport";
import { peersIn } from "../editor/collab/remoteCursors";
import Source from "../editor/Source.svelte";
import { replicaPresence } from "./docSyncReplica.svelte";
import type { Mirror } from "./replica/mirror";
import { applySessionRoster } from "./session.svelte";
import { resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, setTabContentByPerson } from "./tabs.svelte";

installEditorDom();

const TAB = "pumped-tab";
const TEXT = "hello\n";
/// TEXT once "XYZ" went in at its start.
const AHEAD = "XYZhello\n";
/// A peer's selection from 1 to 3 of TEXT.
const PEER = { id: 7, w: "peer-window", anchor: 1, head: 3, version: 1 };
/// The same selection in AHEAD.
const MOVED = { anchor: 4, head: 6 };

type Shown = { anchor: number; head: number } | null;
type Editor = Record<string, unknown>;
const SOURCE = Source as unknown as Component<Record<string, unknown>, Editor>;

const mounted: Editor[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  installDocSockets();
});

afterEach(async () => {
  for (const editor of mounted.splice(0)) unmount(editor);
  document.body.innerHTML = "";
  applySessionRoster({});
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

function hubOf(): Mirror {
  const doc = tabDocFor(TAB);
  if (doc === undefined || doc === "legacy") throw new Error(`the tab holds no hub: ${String(doc)}`);
  return doc;
}

/// A pumped tab of TEXT with no editor mounted; `live` answers its socket's attach first.
async function pumpedTab(live = true): Promise<Mirror> {
  resetLayout([blank(TAB)]);
  await load(TAB, TEXT);
  if (live) goLive();
  await settle();
  return hubOf();
}

/// An editor over the tab's hub as the tab's body mounts one: seeded from the hub's text, with the hub's extension and its presence.
async function mountEditor(): Promise<EditorView> {
  const hub = hubOf();
  const target = document.body.appendChild(document.createElement("div"));
  const props = { value: hub.text(), valueSync: false, autoFocus: false, path: readTab(TAB)!.path, extraExtensions: [hub.extension(), replicaPresence(TAB, hub)] };
  mounted.push(mount(SOURCE, { target, props }));
  for (let i = 0; i < 20 && !target.querySelector(".cm-content"); i += 1) await tick();
  await settle();
  return EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
}

async function unmountEditors(): Promise<void> {
  for (const editor of mounted.splice(0)) unmount(editor);
  await settle();
}

/// The socket relays a caret: `at` over PEER.
function relay(at: Partial<typeof PEER> = {}): void {
  lastDocSocket().deliver({ type: "cursor", ...PEER, ...at });
}

/// Where the editor shows PEER's selection, or null where it shows none.
function shown(view: EditorView): Shown {
  const p = peersIn(view.state).get(PEER.id);
  return p === undefined ? null : { anchor: p.anchor, head: p.head };
}

/// Writes "XYZ" at the start of the editor's content behind CodeMirror's back, as input it has not read yet.
function typeIntoDomAhead(view: EditorView): void {
  const line = view.contentDOM.querySelector(".cm-line");
  if (!line) throw new Error("no line in the content DOM");
  line.prepend(document.createTextNode("XYZ"));
}

/// Lets an editor read the input it holds and the carets that waited for that reach it.
async function readInput(): Promise<void> {
  await settle();
  await vi.advanceTimersByTimeAsync(100);
  await settle();
}

/// The person's change `spec` of the hub's text: what the hub answered, or the error it threw, so a change the hub could not finish fails a test at its assertion.
function personChange(hub: Mirror, spec: ChangeSpec): string {
  try {
    return hub.personChange(ChangeSet.of(spec, hub.text().length));
  } catch (err) {
    return String(err);
  }
}

/// Changes of TEXT, each with the caret a peer had before it and where the change leaves that caret.
const CHANGES: Array<[string, { anchor: number; head: number }, ChangeSpec, string, Shown]> = [
  ["a caret stays before text that goes in at it", { anchor: 2, head: 2 }, [{ from: 0, insert: "AB" }, { from: 2, insert: "XYZ" }], "ABheXYZllo\n", { anchor: 4, head: 4 }],
  ["a selection takes in no text that goes in at its start", { anchor: 1, head: 3 }, { from: 1, insert: "XYZ" }, "hXYZello\n", { anchor: 4, head: 6 }],
  ["a selection takes in no text that goes in at its end", { anchor: 1, head: 3 }, [{ from: 0, insert: "AB" }, { from: 3, insert: "XYZ" }], "ABhelXYZlo\n", { anchor: 3, head: 5 }],
  ["a selection made backwards stays backwards", { anchor: 3, head: 1 }, { from: 0, insert: "XYZ" }, AHEAD, { anchor: 6, head: 4 }],
  ["a selection whose text is replaced is a caret before the new text", { anchor: 1, head: 3 }, { from: 0, to: 5, insert: "abc" }, "abc\n", { anchor: 0, head: 0 }],
  ["a selection replaced up to its head is a caret where its head went", { anchor: 1, head: 5 }, { from: 0, to: 5, insert: "abc" }, "abc\n", { anchor: 3, head: 3 }],
  ["a selection made backwards and replaced up to its anchor is a caret where its head went", { anchor: 5, head: 1 }, { from: 0, to: 5, insert: "abc" }, "abc\n", { anchor: 0, head: 0 }],
  ["a head named past the text's end moves from the end", { anchor: 2, head: 50 }, { from: 0, insert: "XYZ" }, AHEAD, { anchor: 5, head: 9 }],
  ["an anchor named past the text's end moves from the end", { anchor: 50, head: 2 }, { from: 0, insert: "XYZ" }, AHEAD, { anchor: 9, head: 5 }],
];

describe("a pumped tab's peer selection, when text goes in ahead of it", () => {
  test.each<[string, (view: EditorView) => void]>([
    ["the frame came", (view) => (typeIntoDomAhead(view), relay())],
    ["the frame's turn ended", (view) => (relay(), typeIntoDomAhead(view))],
  ])("shows where the text moved it once the editor reads input it held when %s", async (_name, both) => {
    const hub = await pumpedTab();
    const view = await mountEditor();

    both(view);
    const busy = hub.busy();
    await readInput();

    expect({ busy, text: view.state.doc.toString(), peer: shown(view) }).toEqual({ busy: true, text: AHEAD, peer: MOVED });
  });

  test.each<[string, boolean]>([
    ["an editor showed it", true],
    ["no editor had shown it", false],
  ])("shows where the text moved it in an editor mounted after the person's write, where %s before", async (_name, painted) => {
    await pumpedTab();
    if (painted) await mountEditor();
    relay();
    await unmountEditors();

    const wrote = setTabContentByPerson(readTab(TAB)!, AHEAD);
    const view = await mountEditor();

    expect({ wrote, text: view.state.doc.toString(), peer: shown(view) }).toEqual({ wrote: "applied", text: AHEAD, peer: MOVED });
  });

  test("shows where the text moved it in an editor mounted after a peer's edit", async () => {
    await pumpedTab();
    relay();
    await settle();

    lastDocSocket().deliver(peer(TEXT.length, { from: 0, insert: "XYZ" }, 1));
    await settle();
    const view = await mountEditor();

    expect({ text: view.state.doc.toString(), peer: shown(view) }).toEqual({ text: AHEAD, peer: MOVED });
  });

  test("shows where the text moved it when the person typed in the turn the frame came, in an editor that mounts again too", async () => {
    await pumpedTab();
    const view = await mountEditor();

    relay();
    view.dispatch({ changes: { from: 0, insert: "XYZ" }, userEvent: "input.type" });
    await settle();
    const typedIn = shown(view);
    await unmountEditors();
    const again = await mountEditor();

    expect({ typedIn, again: shown(again), text: again.state.doc.toString() }).toEqual({ typedIn: MOVED, again: MOVED, text: AHEAD });
  });
});

describe("a pumped tab's peer caret through a change of the text", () => {
  test.each(CHANGES)("made with no editor mounted: %s", async (_name, at, spec, text, moved) => {
    const hub = await pumpedTab();
    relay(at);
    await settle();

    const changed = personChange(hub, spec);
    const view = await mountEditor();

    expect({ changed, text: view.state.doc.toString(), peer: shown(view) }).toEqual({ changed: "applied", text, peer: moved });
  });

  // An editor's own field moves a caret it shows; the tab keeps the caret for the editors that come later. Both follow one rule.
  test.each(CHANGES)("made in an editor that shows it, and in one mounted after: %s", async (_name, at, spec, text, moved) => {
    const hub = await pumpedTab();
    const view = await mountEditor();
    relay(at);
    await settle();

    const changed = personChange(hub, spec);
    await settle();
    const after = await mountEditor();

    expect({ changed, text: after.state.doc.toString(), showedIt: shown(view), after: shown(after) }).toEqual({ changed: "applied", text, showedIt: moved, after: moved });
  });
});

describe("a pumped tab's peer caret the socket moved after the text changed", () => {
  test.each<[string, boolean]>([
    ["an editor mounted", true],
    ["no editor mounted", false],
  ])("is where the socket says, with %s through the change", async (_name, mountedThrough) => {
    await pumpedTab();
    if (mountedThrough) await mountEditor();
    relay();
    await settle();
    const wrote = setTabContentByPerson(readTab(TAB)!, AHEAD);
    await settle();

    relay({ anchor: 0, head: 2 });
    await settle();
    await unmountEditors();
    const view = await mountEditor();

    expect({ wrote, text: view.state.doc.toString(), peer: shown(view) }).toEqual({ wrote: "applied", text: AHEAD, peer: { anchor: 0, head: 2 } });
  });

  test("is where a snapshot answer of another text says, which names its carets in its own text", async () => {
    await pumpedTab(false);
    const view = await mountEditor();

    lastDocSocket().deliver(hello(), snapshot(AHEAD, 1, "gap", 0, { cursors: [PEER] }));
    await settle();
    const showedIt = shown(view);
    await unmountEditors();
    const again = await mountEditor();

    expect({ text: again.state.doc.toString(), showedIt, again: shown(again) }).toEqual({ text: AHEAD, showedIt: { anchor: 1, head: 3 }, again: { anchor: 1, head: 3 } });
  });
});
