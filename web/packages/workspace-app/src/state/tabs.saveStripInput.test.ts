// @vitest-environment jsdom
//
// The person's Save of a pumped tab, with their setting to strip trailing whitespace on save, while an editor view over its hub holds input CodeMirror has not read yet (a commit that waits for the view's next frame). The strip is built over the text with that input read, so the trailing whitespace it typed is stripped in the Save's own exchange and never reaches the server, and nothing is written by the files route. A live preedit that ends a line with a space is still not stripped. Each page is a simulated one through the real tab, registry, offers and sync modules, with the server's part played on the page's socket doubles and a stubbed sync route.

import { ChangeSet, Text } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { hubOf, pumpedPage, queueOf, tabOf } from "../__tests__/pumpedPage";
import { closePages, settle, type Page } from "../__tests__/recoveryHarness";
import { diskState, echo, flushFrame, hello, L1, pushOk, resume } from "../__tests__/replicaPump";
import type { PushFrame } from "./replica/wire";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const DISK = "hello\n";

let manager: FakeLockManager;
const views: Array<{ destroy(): void }> = [];

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  for (const view of views.splice(0)) view.destroy();
  closePages();
  vi.restoreAllMocks();
  localStorage.clear();
  document.body.replaceChildren();
});

/// Sets the person's setting in the page's own module graph.
async function stripOnSave(on: boolean): Promise<void> {
  const { editorToolsPrefs } = await import("./editorTools.svelte");
  editorToolsPrefs.stripTrailingWhitespaceOnSave = on;
}

interface SyncBody {
  readonly version?: number;
  readonly push?: PushFrame;
  readonly flush?: boolean;
}

/// Stubs the page's sync route as a server that holds `held` and takes every push it carries and writes the file clean. Returns the text each request left on the server and whether it asked for a flush.
function syncRoute(p: Page, held: string): Array<{ server: string; flush: boolean }> {
  const sent: Array<{ server: string; flush: boolean }> = [];
  let server = held;
  vi.spyOn(p.client.api, "docSync").mockImplementation(async (raw) => {
    const body = raw as SyncBody;
    const push = body.push;
    for (const u of push?.updates ?? []) server = ChangeSet.fromJSON(u.changes).apply(Text.of(server.split("\n"))).toString();
    sent.push({ server, flush: body.flush === true });
    const frames = push === undefined
      ? [hello(), resume(body.version, L1), ...diskState(), flushFrame(false)]
      : [hello(), resume(push.version, L1), ...diskState(), echo(push), pushOk(push.version + push.updates.length, L1), flushFrame(false)];
    return { status: 200, body: { frames } };
  });
  return sent;
}

/// A pumped page that holds DISK, which the server took, with an editor view of the page's own CodeMirror over its hub.
async function mountedPage() {
  const p = await pumpedPage(manager, "a");
  p.sync!.goLive();
  await settle(p);
  const { EditorView } = await import("@codemirror/view");
  const { EditorState } = await import("@codemirror/state");
  const hub = hubOf(p);
  const parent = document.body.appendChild(document.createElement("div"));
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
  views.push(view);
  return { p, hub, view };
}

/// Writes `text` at the end of the view's first line behind CodeMirror's back, as input it has not read yet.
function typeIntoDom(view: { contentDOM: HTMLElement }, text: string): void {
  const line = view.contentDOM.querySelector(".cm-line");
  if (!line) throw new Error("no line in the content DOM");
  line.append(document.createTextNode(text));
}

describe("the person's Save of a pumped tab whose editor holds input it has not read, with strip on save", () => {
  test("strips the trailing whitespace of that input in the Save's own exchange, and the files route writes nothing", async () => {
    const { p, hub, view } = await mountedPage();
    await stripOnSave(true);
    const sent = syncRoute(p, DISK);
    const write = vi.spyOn(p.client.api, "write");

    typeIntoDom(view, "  ");
    const unread = hub.busy();
    await p.tabs.saveTab(tabOf(p));
    await settle(p);

    expect({
      unread, sent, writes: write.mock.calls.length, text: hub.text(), view: view.state.doc.toString(), content: tabOf(p).content,
      queue: queueOf(p), status: p.tabDocs.replicaReadingOf(tabOf(p))?.status ?? null,
    }).toEqual({
      unread: true, sent: [{ server: DISK, flush: true }], writes: 0, text: DISK, view: DISK, content: DISK, queue: [], status: "saved",
    });
  });

  test("still strips nothing of a live preedit that ends a line with a space", async () => {
    const { p, hub, view } = await mountedPage();
    Object.defineProperty(view, "composing", { configurable: true, get: () => true });
    view.dispatch({ changes: { from: 5, insert: "a " }, userEvent: "input.type.compose" });
    await settle(p);
    p.sync!.land();
    await settle(p);
    await stripOnSave(true);
    const sent = syncRoute(p, "helloa \n");
    const write = vi.spyOn(p.client.api, "write");

    await p.tabs.saveTab(tabOf(p));
    await settle(p);

    expect({ sent, writes: write.mock.calls.length, text: hub.text(), view: view.state.doc.toString() }).toEqual({
      sent: [{ server: "helloa \n", flush: true }], writes: 0, text: "helloa \n", view: "helloa \n",
    });
  });
});
