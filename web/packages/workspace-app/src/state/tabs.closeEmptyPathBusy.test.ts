// @vitest-environment jsdom
//
// The status line of a close whose discard of an empty file the files route refuses with 503. The file is kept, the tab closes and the delete is not sent again whatever the refusal says; the line says the path is busy where the route answers `path_busy`, the code it sends while another operation holds the path for a moment, and that the workspace is closing or being reset for every other 503.

import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { json, recordRequests, stopRecordingRequests, type RecordedRequest } from "../__tests__/fetch";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { setNotifyHandler } from "./notify.svelte";
// The store installs its own notify handler as it loads, which a close can load it for: loaded first, the handler each test installs is the one that hears the close.
import "./store.svelte";
import { closeTab, clearRecentlyClosedTabsForTest } from "./tabs.svelte";

const TAB = "empty-tab";
const PATH = "notes/a.md";

let notes: string[] = [];
let requests: RecordedRequest[] = [];

beforeEach(() => {
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  // A tab that read the file empty and holds nothing else: its close deletes the file it read, and asks for an empty one.
  resetLayout([fileTab({ id: TAB, path: PATH, content: "", saved: "", openedEmpty: true })]);
});

afterEach(() => {
  stopRecordingRequests();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  resetLayout([]);
});

/// The files route answers every delete with a 503 carrying `body` and the server's `Retry-After: 1`.
function refuseDeletes(body: Record<string, unknown>): void {
  requests = recordRequests(() => json(body, { status: 503, headers: { "retry-after": "1" } }));
}

/// The deletes sent, as the path and the empty-only flag each named.
function deletes(): Array<{ path: string; ifEmpty: string | null }> {
  return requests.filter((r) => r.method === "DELETE").map((r) => ({ path: r.path, ifEmpty: r.query.get("if_empty") }));
}

describe("the close's discard of an empty file, refused with 503", () => {
  test("for a busy path: the file is kept, the tab closes, the delete is not sent again and the status line says the path is busy", async () => {
    refuseDeletes({ error: "path busy", code: "path_busy" });

    await closeTab("pane-test", TAB);

    expect({ deletes: deletes(), open: readTab(TAB) !== undefined, notes }).toEqual({
      deletes: [{ path: `/api/fs/${PATH}`, ifEmpty: "1" }],
      open: false,
      notes: ["Closed a.md without deleting the file: the path is busy"],
    });
  });

  test.each([
    ["no code", { error: "the workspace is closing or being reset, so the delete was not applied; retry once it is open" }],
    ["another code", { error: "the server holds edits it has not written", code: "write_unflushed" }],
  ] as const)("with %s: the status line says the workspace is closing or being reset", async (_name, body) => {
    refuseDeletes(body);

    await closeTab("pane-test", TAB);

    expect({ deletes: deletes(), open: readTab(TAB) !== undefined, notes }).toEqual({
      deletes: [{ path: `/api/fs/${PATH}`, ifEmpty: "1" }],
      open: false,
      notes: ["Closed a.md without deleting the file: the workspace is closing or being reset"],
    });
  });
});
