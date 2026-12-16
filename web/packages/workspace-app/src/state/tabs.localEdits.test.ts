// @vitest-environment jsdom
//
// The person's edits counted by the tab module for a tab no hub holds: an
// edit a live session or a board notes (`noteLocalEdit`) moves the count
// its resolutions read and the count of the tab's lifetime, and the
// person's whole-text write and strip move both, while a write or a strip
// that changes nothing moves neither.

import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { localEditRevision } from "./recoveryCopies.svelte";
import { localEditsForTests, noteLocalEdit, setTabContentByPerson, stripTabTrailingWhitespace } from "./tabs.svelte";

afterEach(() => {
  resetLayout([]);
});

/// Both counts of the tab `id`, as they read now.
function counts(id: string) {
  return { session: localEditsForTests(id), lifetime: localEditRevision(readTab(id)!.tabLifetimeId) };
}

describe("noteLocalEdit", () => {
  test("moves the tab's own count and its lifetime's", () => {
    resetLayout([fileTab({ id: "noted" })]);
    const before = counts("noted");
    noteLocalEdit("noted");

    expect(counts("noted")).toEqual({ session: before.session + 1, lifetime: before.lifetime + 1 });
  });

  test("of a tab the layout does not hold, still moves the tab's own count", () => {
    resetLayout([]);
    const before = localEditsForTests("closed");
    noteLocalEdit("closed");

    expect(localEditsForTests("closed")).toBe(before + 1);
  });
});

describe("the person's write of a tab no hub holds", () => {
  test("moves both counts when it changes the text, and neither when it does not", () => {
    resetLayout([fileTab({ id: "written", content: "one", saved: "one" })]);
    const before = counts("written");
    const same = setTabContentByPerson(readTab("written")!, "one");
    const unchanged = counts("written");
    const changed = setTabContentByPerson(readTab("written")!, "two");

    expect({ same, unchanged, changed, after: counts("written") }).toEqual({
      same: "applied", unchanged: before, changed: "applied", after: { session: before.session + 1, lifetime: before.lifetime + 1 },
    });
  });

  test("a strip moves both counts when it deletes whitespace, and neither when there is none", () => {
    resetLayout([fileTab({ id: "stripped", content: "a  \nb", saved: "a  \nb" })]);
    const before = counts("stripped");
    stripTabTrailingWhitespace(readTab("stripped")!);
    const stripped = { content: readTab("stripped")!.content, counts: counts("stripped") };
    stripTabTrailingWhitespace(readTab("stripped")!);

    expect({ stripped, again: counts("stripped") }).toEqual({
      stripped: { content: "a\nb", counts: { session: before.session + 1, lifetime: before.lifetime + 1 } },
      again: { session: before.session + 1, lifetime: before.lifetime + 1 },
    });
  });
});
