// @vitest-environment jsdom
//
// The terms the tabs module gives the recovery copies for a tab it holds:
// what keeps a tab's copy.

import { afterEach, describe, expect, test } from "vitest";
import { needsCopy } from "./recoveryCopies.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";

afterEach(() => {
  resetLayout();
});

describe("what keeps a tab's recovery copy", () => {
  test("a live push of the tab's with no answer keeps it over text that reads saved, and its answer lets it go", () => {
    resetLayout([
      fileTab({ id: "pushed", path: "notes/a.md", mode: "source", content: "typed", saved: "typed", unresolvedLivePush: true }),
    ]);
    const tab = readTab("pushed")!;
    const inDoubt = needsCopy(tab);
    tab.unresolvedLivePush = false;

    expect({ inDoubt, answered: needsCopy(tab) }).toEqual({ inDoubt: true, answered: false });
  });
});
