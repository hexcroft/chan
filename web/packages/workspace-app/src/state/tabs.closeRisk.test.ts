// @vitest-environment jsdom
//
// The copy protection the tabs module answers for the recovery registry
// covers every tab the close's reading holds at risk, through the predicate
// that reading registers, and only while it is registered.

import { flushSync } from "svelte";
import { afterEach, describe, expect, test } from "vitest";

import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { needsCopy } from "./recoveryCopies.svelte";
import { registerCloseRisk } from "./tabs.svelte";

afterEach(() => {
  registerCloseRisk(null);
  resetLayout([]);
  flushSync();
});

describe("the close's reading in copy protection", () => {
  test("a clean tab the reading holds at risk needs a copy while the reading is registered, and a tab it does not hold needs none", () => {
    resetLayout([fileTab({ id: "held", path: "notes/held.md" }), fileTab({ id: "free", path: "notes/free.md" })]);
    const held = readTab("held")!;
    const free = readTab("free")!;
    const before = needsCopy(held);
    registerCloseRisk((t) => t.id === "held");
    const registered = { held: needsCopy(held), free: needsCopy(free) };
    registerCloseRisk(null);
    expect({ before, registered, after: needsCopy(held) }).toEqual({
      before: false,
      registered: { held: true, free: false },
      after: false,
    });
  });

  test("a tab the protection already covers stays covered whatever the reading says", () => {
    resetLayout([fileTab({ id: "typed", content: "typed", saved: "base" })]);
    registerCloseRisk(() => false);
    expect(needsCopy(readTab("typed")!)).toBe(true);
  });
});
