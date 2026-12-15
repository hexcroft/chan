import { describe, expect, test } from "vitest";
import { merge3 } from "./merge3";

const lines = (...l: string[]): string => l.join("\n");

// More distinct lines than `changedLineRuns` can tell apart, so each side
// falls back to one run between the alike prefix and the alike suffix.
const MANY = Array.from({ length: 70_000 }, (_, i) => `line ${i}`);

describe("merge3", () => {
  test("edits on lines apart from each other both merge", () => {
    expect(merge3(lines("a", "b", "c", "d", "e"), lines("A", "b", "c", "d", "e"), lines("a", "b", "c", "d", "E")))
      .toEqual({ text: lines("A", "b", "c", "d", "E"), conflicts: 0 });
  });

  test("the same edit on both sides is taken once", () => {
    expect(merge3(lines("a", "b", "c"), lines("a", "B", "c"), lines("a", "B", "c")))
      .toEqual({ text: lines("a", "B", "c"), conflicts: 0 });
    expect(merge3(lines("a", "b"), lines("a", "x", "b"), lines("a", "x", "b")))
      .toEqual({ text: lines("a", "x", "b"), conflicts: 0 });
  });

  test("overlapping edits conflict and take mine", () => {
    expect(merge3(lines("a", "b", "c", "d"), lines("a", "B", "C", "d"), lines("a", "b", "X", "d")))
      .toEqual({ text: lines("a", "B", "C", "d"), conflicts: 1 });
  });

  test("edits on adjacent lines conflict", () => {
    expect(merge3(lines("a", "b", "c", "d"), lines("a", "B", "c", "d"), lines("a", "b", "C", "d")))
      .toEqual({ text: lines("a", "B", "c", "d"), conflicts: 1 });
  });

  test("two insertions at one line conflict", () => {
    expect(merge3(lines("a", "b"), lines("a", "x", "b"), lines("a", "y", "b")))
      .toEqual({ text: lines("a", "x", "b"), conflicts: 1 });
  });

  test("a cluster joined through the other side keeps the base lines mine left inside it", () => {
    // Mine edits b and e, theirs edits c, d and f: neither of mine touches
    // the other, but each touches one of theirs, so b through f is one
    // conflict and mine's side of it keeps c, d and f from the base.
    const base = lines("a", "b", "c", "d", "e", "f", "g");
    expect(merge3(base, lines("a", "B", "c", "d", "E", "f", "g"), lines("a", "b", "C", "D", "e", "F", "g")))
      .toEqual({ text: lines("a", "B", "c", "d", "E", "f", "g"), conflicts: 1 });
  });

  test("a cluster only theirs changed is kept beside a conflict resolved to mine", () => {
    const base = lines("a", "b", "c", "d", "e", "f", "g");
    expect(merge3(base, lines("a", "mine", "c", "D", "e", "f", "g"), lines("a", "theirs", "c", "d", "e", "F", "g")))
      .toEqual({ text: lines("a", "mine", "c", "D", "e", "F", "g"), conflicts: 1 });
  });

  test("the same move on both sides merges beside edits apart from it", () => {
    const base = lines("a", "b", "c", "d", "e", "f", "g", "h");
    expect(merge3(base, lines("b", "c", "a", "d", "e", "f", "g", "H"), lines("b", "c", "a", "d", "E", "f", "g", "h")))
      .toEqual({ text: lines("b", "c", "a", "d", "E", "f", "g", "H"), conflicts: 0 });
  });

  describe("a merge that changes how often a line occurs, where all three agree, conflicts", () => {
    // Both sides move the one `a`, each to its own place: the deletion they
    // share is taken once and both insertions are kept.
    const doubling = { base: "a\nb\nc\nd\ne", one: "b\nc\na\nd\ne", other: "b\nc\nd\ne\na", text: "b\nc\na\nd\ne\na" };
    // Each side moves a different `a` to one place: both deletions are taken
    // and the insertion they share once.
    const dropping = { base: "a\nb\nc\nd\ne\na", one: "b\nc\na\nd\ne\na", other: "a\nb\nc\na\nd\ne", text: "b\nc\na\nd\ne" };

    test.each([["doubling", doubling], ["dropping", dropping]])("%s a moved line, with either side as mine", (_name, c) => {
      expect(merge3(c.base, c.one, c.other)).toEqual({ text: c.text, conflicts: 1 });
      expect(merge3(c.base, c.other, c.one)).toEqual({ text: c.text, conflicts: 1 });
    });
  });

  test("conflicts count clusters", () => {
    const base = lines("a", "b", "c", "d", "e");
    expect(merge3(base, lines("A1", "b", "c", "d", "E1"), lines("A2", "b", "c", "d", "E2")))
      .toEqual({ text: lines("A1", "b", "c", "d", "E1"), conflicts: 2 });
  });

  test("a final newline added on one side merges with an edit on the other", () => {
    expect(merge3("a\nb\nc", "a\nb\nc\n", "A\nb\nc")).toEqual({ text: "A\nb\nc\n", conflicts: 0 });
    expect(merge3("a\nb\nc", "A\nb\nc", "a\nb\nc\n")).toEqual({ text: "A\nb\nc\n", conflicts: 0 });
  });

  test("a final newline removed on one side merges with an edit on the other", () => {
    expect(merge3("a\nb\nc\n", "A\nb\nc\n", "a\nb\nc")).toEqual({ text: "A\nb\nc", conflicts: 0 });
    expect(merge3("a\nb\nc\n", "a\nb\nc", "A\nb\nc\n")).toEqual({ text: "A\nb\nc", conflicts: 0 });
  });

  test("a final newline added on both sides is taken once", () => {
    expect(merge3("a\nb", "a\nb\n", "a\nb\n")).toEqual({ text: "a\nb\n", conflicts: 0 });
  });

  test("a final newline removed beside an edit of the last line conflicts", () => {
    expect(merge3("a\nb\n", "a\nb", "a\nB\n")).toEqual({ text: "a\nb", conflicts: 1 });
  });

  test("no edits merge to the base", () => {
    expect(merge3("", "", "")).toEqual({ text: "", conflicts: 0 });
    expect(merge3("a\nb\n", "a\nb\n", "a\nb\n")).toEqual({ text: "a\nb\n", conflicts: 0 });
  });

  test("identical texts past the distinct-line limit merge to the base", () => {
    const base = MANY.join("\n");
    const merged = merge3(base, base, base);
    expect(merged.conflicts).toBe(0);
    expect(merged.text === base).toBe(true);
  });

  test("past the distinct-line limit an edit of the last line merges against an unchanged side", () => {
    // The unchanged side's fallback run is empty and sits at the end of the
    // text, where it would touch the edit of the last line.
    const base = MANY.join("\n");
    const edited = [...MANY];
    edited[MANY.length - 1] = "edited";
    const mine = edited.join("\n");
    const merged = merge3(base, mine, base);
    expect(merged.conflicts).toBe(0);
    expect(merged.text === mine).toBe(true);
    const theirs = merge3(base, base, mine);
    expect(theirs.conflicts).toBe(0);
    expect(theirs.text === mine).toBe(true);
  });
});
