// @vitest-environment jsdom
//
// The reason an unforced `cs pane close` gives for a tab it leaves. Its
// targets are read at the page's receipt of the command, the input their
// editors hold included: a tab the caller's own reason blocked then keeps
// that reason, and a tab edited after the receipt answers that it changed
// during the close, even when it now holds unsaved text too.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred } from "../__tests__/closePreflightHost";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api, sessionWindowId } from "../api/client";
import { resetClosePreflightForTests } from "./closePreflight.svelte";
import { onWatchEvent } from "./store.svelte";
import { layout, saveTab, setTabContentByPerson, type LeafNode, type Tab } from "./tabs.svelte";
import { newUuid } from "./ids";

type Reply = { ok: boolean; summary: string; blocked: { tab: string; reason: string }[] };
type WriteAnswer = Awaited<ReturnType<typeof api.write>>;

const SAVED = "saved\n";
let replies: Reply[] = [];

beforeEach(() => {
  replies = [];
  vi.spyOn(api, "windowReply").mockImplementation(async (body) => {
    replies.push((body as { payload: Reply }).payload);
    return undefined as never;
  });
});

afterEach(() => {
  resetClosePreflightForTests();
  resetLayout();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

function pane(tabs: Tab[]): void {
  layout.nodes = { "pane-0": { kind: "leaf", id: "pane-0", tabs, activeTabId: tabs[0]?.id ?? null } as LeafNode };
  layout.rootId = "pane-0";
  layout.activePaneId = "pane-0";
  layout.focusColor = "blue";
  flushSync();
}

function file(id: string, path: string, content: string): Tab {
  return fileTab({ id, path, tabLifetimeId: newUuid(), mode: "source", content, saved: SAVED, savedMtimeNs: "100" });
}

describe("an unforced cs pane close", () => {
  test("a tab blocked at the receipt keeps its reason when edited during the close, and a tab clean then and edited during it changed during close", async () => {
    vi.useFakeTimers();
    pane([file("t1", "notes/a.md", "typed\n"), file("t2", "notes/b.md", SAVED)]);
    const write = deferred<WriteAnswer>();
    vi.spyOn(api, "write").mockImplementation(() => write.promise);
    // A save of the first tab runs, so the close waits its whole budget.
    const saving = saveTab(readTab("t1")!);
    onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "pane_exec", request_id: "pane-exec", op: { kind: "close_pane", pane_id: "pane-0" } });
    await vi.advanceTimersByTimeAsync(100);
    setTabContentByPerson(readTab("t1")!, "typed more\n");
    setTabContentByPerson(readTab("t2")!, "typed in b\n");
    flushSync();
    await vi.advanceTimersByTimeAsync(2_000);
    await vi.waitFor(() => expect(replies).toHaveLength(1));
    write.resolve({ mtime: 200, mtime_ns: "200000000000" } as WriteAnswer);
    await saving;

    expect({ reply: replies[0], open: [readTab("t1") !== undefined, readTab("t2") !== undefined] }).toEqual({
      reply: {
        ok: false,
        summary: "blocked 2 tab(s)",
        blocked: [
          { tab: "a.md", reason: "unsaved changes" },
          { tab: "b.md", reason: "changed during close" },
        ],
      },
      open: [true, true],
    });
  });
});
