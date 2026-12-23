// @vitest-environment jsdom
//
// The editor's Remove trailing whitespace command on a tab a hub holds: it
// deletes exactly the runs the strip removes, built over the hub's text, so a
// live preedit beside them stays and nothing is written back over it. On a
// legacy tab it writes the stripped text as it always has. The hub's pump
// dials a document socket that is never answered, so nothing leaves its queue.

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../caretIndex");

import "../docSyncReplica.svelte";
import { installDocSockets } from "../../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../../__tests__/tabs";
import { api } from "../../api/client";
import { setSocketFactory } from "../../api/transport";
import type { FileResponse } from "../../api/types";
import { commandById } from "../commands";
import type { Mirror } from "../replica/mirror";
import { queueOf } from "../replica/replica";
import { pumpFor, resetTabDocsForTests, tabDocFor } from "../tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, refreshTabFromDisk } from "../tabs.svelte";

import "./editor";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "hub-tab";
const PATH = "notes/a.md";
/// A line separator: it ends a line for the strip but not for the editor.
const LS = "\u2028";
/// The commit that ends the composition.
const COMMIT = "\u65e5";

let views: EditorView[] = [];

beforeEach(() => installDocSockets());

afterEach(async () => {
  for (const view of views.splice(0)) view.destroy();
  document.body.innerHTML = "";
  vi.restoreAllMocks();
  resetTabDocsForTests();
  setSocketFactory(null);
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
});

/// The active tab, loaded with `text` from the file.
async function load(text: string): Promise<void> {
  const answer: FileResponse = {
    path: PATH, content: text, mtime: 2, mtime_ns: "2000", authority_version: null, writable: true, max_editable_bytes: 2097152,
  };
  vi.spyOn(api, "readStream").mockResolvedValue(answer);
  resetLayout([fileTab({ id: TAB, path: PATH, content: "", saved: "", mode: "source" })]);
  expect(await refreshTabFromDisk(TAB)).toBe("installed");
}

function hubOf(): Mirror {
  const doc = tabDocFor(TAB);
  if (doc === undefined || doc === "legacy") throw new Error(`the tab holds no hub: ${String(doc)}`);
  return doc;
}

/// An editor view on the hub, whose composition the test sets.
function openView(hub: Mirror): { view: EditorView; ime: { composing: boolean } } {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
  const ime = { composing: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => ime.composing });
  views.push(view);
  return { view, ime };
}

function strip(): void {
  commandById("app.editor.stripTrailingWs")!.run();
}

describe("Remove trailing whitespace", () => {
  test("on a hub tab whose view composes, deletes both runs and keeps the live preedit, which the composition's commit then replaces", async () => {
    await load(`a ${LS}b `);
    const hub = hubOf();
    expect(pumpFor(TAB), "the hub's load bound a pump").toBeDefined();
    const { view, ime } = openView(hub);
    ime.composing = true;
    view.dispatch({ changes: { from: 1, insert: "nih" }, selection: { anchor: 4 }, userEvent: "input.type.compose" });
    expect(hub.text()).toBe(`anih ${LS}b `);
    const before = queueOf(hub.replica()).length;

    strip();
    const stripped = { text: hub.text(), content: readTab(TAB)!.content, queued: queueOf(hub.replica()).length - before };
    view.dispatch({ changes: { from: 1, to: 4, insert: COMMIT }, userEvent: "input.type.compose" });
    ime.composing = false;
    // The view takes the strip it held at its release: a frame, then a zero
    // timeout.
    await new Promise((resolve) => requestAnimationFrame(() => setTimeout(resolve, 0)));

    const committed = `a${COMMIT}${LS}b`;
    expect({ stripped, committed: { text: hub.text(), content: readTab(TAB)!.content, view: view.state.doc.toString() } }).toEqual({
      stripped: { text: `anih${LS}b`, content: `anih${LS}b`, queued: 1 },
      committed: { text: committed, content: committed, view: committed },
    });
  });

  // A guard: the legacy route is the text strip, written as the tab's text.
  test("on a legacy tab writes the stripped text", async () => {
    localStorage.setItem("chan.docsync", "0");
    await load(`a ${LS}b `);
    const doc = tabDocFor(TAB);

    strip();

    expect({ hub: doc !== undefined && doc !== "legacy", content: readTab(TAB)!.content }).toEqual({ hub: false, content: `a${LS}b` });
  });
});
