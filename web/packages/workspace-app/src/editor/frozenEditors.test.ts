// @vitest-environment jsdom
//
// While a close holds an editor's tab frozen, the person's own edits are
// dropped: a close that has captured the text must not see a key land after
// that capture. What a peer, the bound value, a live session or a hub brings
// still applies, and once the close lets the tab go the person types again.
// Wysiwyg also reads as read only to its widgets while frozen. The Rich
// Prompt's composer is no tab's editor, so a close leaves it taking keys.

import { Transaction, type TransactionSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { flushSync, mount, tick, unmount, type ComponentProps } from "svelte";
// @ts-expect-error Svelte publishes no type for the reactive prop proxy used by its rune transform.
import { proxy } from "svelte/internal/client";
import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/client")>();
  return {
    ...actual,
    api: {
      ...actual.api,
      createDraft: vi.fn(async () => ({ path: draftPath("t") })),
      read: vi.fn(async () => ({ content: "" })),
      write: vi.fn(async () => ({})),
    },
  };
});

import Source from "./Source.svelte";
import { externalValue, sessionChange } from "./base";
import { isWidgetWritable } from "./widgets/writable";
import RichPrompt from "../components/RichPrompt.svelte";
import { closeBarrierOp, lowerCloseBarrier, raiseCloseBarrier } from "../state/closeBarrier.svelte";
import { mirrored } from "../state/replica/mirror";
import { richPrompt, toggleRichPromptSource } from "../state/richPrompt.svelte";
import type { TerminalTab } from "../state/tabs.svelte";
import { draftPath } from "../__tests__/drafts";
import { installEditorDom, mountWysiwyg, unmountWysiwygs } from "../__tests__/wysiwyg";

installEditorDom();

const mounted: Array<Record<string, unknown>> = [];

afterEach(() => {
  const op = closeBarrierOp();
  if (op !== null) lowerCloseBarrier(op);
  for (const c of mounted.splice(0)) unmount(c);
  richPrompt.sourceByTab = {};
  unmountWysiwygs();
  document.body.innerHTML = "";
});

/// Whether the host's close holds the tab frozen, read reactively as the
/// barrier is.
type Freeze = { on: boolean };

async function mountSource(freeze: Freeze): Promise<EditorView> {
  const target = document.createElement("div");
  document.body.append(target);
  mounted.push(
    mount(Source, {
      target,
      props: { value: "hello", path: "note.md", autoFocus: false, frozen: () => freeze.on } as ComponentProps<typeof Source>,
    }),
  );
  flushSync();
  return EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-editor")!)!;
}

async function mountWysiwygEditor(freeze: Freeze): Promise<EditorView> {
  const { view } = await mountWysiwyg({ value: "hello", autoFocus: false, frozen: () => freeze.on });
  return view;
}

const editors = [
  ["Source", mountSource],
  ["Wysiwyg", mountWysiwygEditor],
] as const;

/// A key the person types at the end of the document.
function typeAtEnd(view: EditorView, text: string, extra: Partial<TransactionSpec> = {}): void {
  const end = view.state.doc.length;
  view.dispatch({ changes: { from: end, insert: text }, userEvent: "input.type", ...extra });
}

describe.each(editors)("a mounted %s editor", (_name, mountEditor) => {
  test("drops the person's edit while its tab is frozen, and takes one once the tab is let go", async () => {
    const freeze: Freeze = proxy({ on: false });
    const view = await mountEditor(freeze);
    freeze.on = true;
    flushSync();
    typeAtEnd(view, "!");
    const frozen = view.state.doc.toString();
    freeze.on = false;
    flushSync();
    typeAtEnd(view, "?");

    expect({ frozen, after: view.state.doc.toString() }).toEqual({ frozen: "hello", after: "hello?" });
  });

  test("while frozen, still applies what a peer, the bound value, a session or a hub brings, and a caret move", async () => {
    const freeze: Freeze = proxy({ on: true });
    const view = await mountEditor(freeze);
    flushSync();
    typeAtEnd(view, "1", { annotations: Transaction.remote.of(true) });
    typeAtEnd(view, "2", { annotations: externalValue.of(true) });
    typeAtEnd(view, "3", { annotations: sessionChange.of(true) });
    typeAtEnd(view, "4", { annotations: mirrored.of(true) });
    view.dispatch({ selection: { anchor: 0 } });

    expect({ text: view.state.doc.toString(), caret: view.state.selection.main.head }).toEqual({ text: "hello1234", caret: 0 });
  });
});

describe("a mounted Wysiwyg editor's widgets", () => {
  test("may not write while its tab is frozen, and may once the tab is let go", async () => {
    const freeze: Freeze = proxy({ on: false });
    const view = await mountWysiwygEditor(freeze);
    const before = isWidgetWritable(view);
    freeze.on = true;
    flushSync();
    const frozen = isWidgetWritable(view);
    freeze.on = false;
    flushSync();

    expect({ before, frozen, after: isWidgetWritable(view) }).toEqual({ before: true, frozen: false, after: true });
  });
});

describe.each([
  ["rich", false],
  ["source", true],
] as const)("the Rich Prompt composer in %s mode", (_mode, sourceMode) => {
  /// Mounts the composer over a terminal tab and answers its editor.
  async function mountComposer(): Promise<EditorView> {
    if (sourceMode) toggleRichPromptSource("term-1");
    const tab = {
      kind: "terminal",
      id: "term-1",
      title: "t",
      createdAt: 1,
      broadcastEnabled: false,
      broadcastTargetIds: [],
      richPromptDraftPath: draftPath("t"),
    } as TerminalTab;
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(mount(RichPrompt, { target, props: { tab } }) as Record<string, unknown>);
    const selector = sourceMode ? ".md-source .cm-content" : ".cm-content";
    for (let i = 0; i < 20 && !target.querySelector(selector); i += 1) {
      await tick();
      await Promise.resolve();
    }
    return EditorView.findFromDOM(target.querySelector<HTMLElement>(selector)!)!;
  }

  test("takes the person's key while a close holds the barrier over the whole page", async () => {
    const view = await mountComposer();
    raiseCloseBarrier("op-1", { kind: "page" });
    flushSync();
    typeAtEnd(view, "!");

    expect(view.state.doc.toString()).toBe("!");
  });
});
