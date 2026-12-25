// The demo answers a request for a draft whose lifetime it no longer holds
// the way the server does: 409 with the `draft_stale` code, the draft's
// name, and the server's own error text, so a page reading the refusal
// behaves the same against the demo as against a real server.

import { describe, expect, test } from "vitest";

import type { MockWorkspaceData } from "./data";
import { DemoDraftRefusal, DemoDrafts } from "./drafts";

const DATA: MockWorkspaceData = {
  metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1, fileCount: 0, textCount: 0 },
  files: [],
};

/// The refusal `pin` throws for `path` and `draftId`, or a failure when it
/// returns.
function refusalOf(drafts: DemoDrafts, path: string, draftId: string | null | undefined): DemoDraftRefusal {
  try {
    drafts.pin(path, draftId);
  } catch (e) {
    expect(e).toBeInstanceOf(DemoDraftRefusal);
    return e as DemoDraftRefusal;
  }
  throw new Error(`pin(${path}, ${String(draftId)}) was not refused`);
}

function expectStale(refusal: DemoDraftRefusal, name: string): void {
  const error = `draft \`${name}\` closed or its name was reused; refetch its identity`;
  expect(refusal.status).toBe(409);
  expect(refusal.body).toEqual({ error, code: "draft_stale", name });
  expect(refusal.message).toBe(error);
}

describe("DemoDrafts.pin", () => {
  test("refuses the id of a draft that was closed as stale", () => {
    const drafts = new DemoDrafts(DATA);
    const draft = drafts.create();
    expect(drafts.pin(draft.path, draft.primary.draft_id)).toBe(draft.name);

    drafts.discard(draft.primary);

    expectStale(refusalOf(drafts, draft.path, draft.primary.draft_id), draft.name);
  });

  test("refuses the id of a draft whose name a later draft took as stale", () => {
    const drafts = new DemoDrafts(DATA);
    const draft = drafts.create();

    drafts.adopt({ path: draft.path, draft_id: "a-later-lifetime" }, "");

    expectStale(refusalOf(drafts, draft.path, draft.primary.draft_id), draft.name);
    expect(drafts.pin(draft.path, "a-later-lifetime")).toBe(draft.name);
  });

  test("refuses a live draft's path under another id or no id as stale", () => {
    const drafts = new DemoDrafts(DATA);
    const draft = drafts.create();

    expectStale(refusalOf(drafts, draft.path, "another-lifetime"), draft.name);
    expectStale(refusalOf(drafts, draft.path, null), draft.name);
    expectStale(refusalOf(drafts, draft.path, undefined), draft.name);
    expectStale(refusalOf(drafts, draft.path, ""), draft.name);
    expect(drafts.pin(draft.path, draft.primary.draft_id)).toBe(draft.name);
  });
});
