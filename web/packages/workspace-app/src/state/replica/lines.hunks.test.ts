// The server logs a whole-text replacement (an HTTP save, a change on disk, a reload from disk) as one change set of line hunks: `synthetic_changes` in crates/chan-server/src/doc_sessions/mod.rs replaces each changed hunk's whole lines and retains the lines between hunks, or, where it falls back, replaces every changed line whole as one span. fixtures/line-hunks/mapping.json holds the change sets it logs, as named pairs and as generated pairs of short lines and of prose-length ones. The Rust test `line_hunk_mapping_fixture_is_current` fails while the fixture is not what the server sends; CHAN_RECORD_LINE_HUNKS=1 makes it record it.
//
// The page builds a change of whole lines too (`lineChange`), wherever it knows a change only as two texts. Every pair of the fixture, taken as the one text and the other, pins that the change replaces whole changed lines and keeps whole lines, so another writer's change that lands first removes nothing from a line the page's text changed.

import { readFileSync } from "node:fs";
import { describe, expect, test } from "vitest";
import { ChangeSet, EditorState } from "@codemirror/state";
import { lineChange } from "./lines";

type HandCase = { name: string; old: string; new: string; changes: unknown };
type Case = { old: string; new: string; changes: unknown };

// Relative to the package directory vitest runs from.
const FIXTURE = "../../../fixtures/line-hunks/mapping.json";
const fixture = JSON.parse(readFileSync(FIXTURE, "utf8")) as { hand: HandCase[]; cases: Case[] };

const applied = (text: string, changes: ChangeSet): string => changes.apply(EditorState.create({ doc: text }).doc).toString();

/// The parts of `old` that `changes` keeps which are not runs of whole lines: a kept part begins where a line begins, and ends where a line ends, with that line's newline or before it.
function keptPartLines(old: string, changes: ChangeSet): string[] {
  const broken: string[] = [];
  let from = 0;
  const kept = (to: number) => {
    if (to > from) {
      const begins = from === 0 || old[from - 1] === "\n";
      const ends = to === old.length || old[to - 1] === "\n" || old[to] === "\n";
      if (!begins || !ends) broken.push(old.slice(from, to));
    }
  };
  changes.iterChangedRanges((fromA, toA) => {
    kept(fromA);
    from = toA;
  });
  kept(old.length);
  return broken;
}

/// The shapes a change of whole lines has to get right at the edges of a text, each as a test of an (old, new) pair.
const SHAPES: Record<string, (old: string, now: string) => boolean> = {
  "astral text": (old, now) => /[\u{10000}-\u{10ffff}]/u.test(old + now),
  "an empty old text": (old) => old === "",
  "an empty new text": (_old, now) => now === "",
  "a final newline taken or given": (old, now) => old.endsWith("\n") !== now.endsWith("\n"),
  "a line repeated": (old) => new Set(old.split("\n")).size < old.split("\n").length,
};

/// Every pair the property below runs over: a few written here, then each pair of the fixture.
const PAIRS: [string, string][] = [
  ["[P1]\n[X1]\nhello", "hello\n[T1]\n[T2]"],
  ["hello", "hello\n[T1]"],
  ["hello\n[T1]", "hello"],
  ["a\n\nb", "x\n\ny"],
  ["one\ntwo\nthree\n", "one\n2\nthree\n"],
  ["", "typed"],
  ["typed", ""],
  ["same end\n", "same end"],
  ["alpha\nbeta\ngamma", "alpha\nbeta two\nbeta\ngamma"],
  ["a\nb\nc\n", "a\nB\nc\n"],
  ["hello", "hello world"],
  ...[...fixture.hand, ...fixture.cases].map((c): [string, string] => [c.old, c.new]),
];

describe("the line hunks the server logs for a whole-text replacement", () => {
  test("the fixture's change sets turn each old text into its new text", () => {
    expect(fixture.cases.length).toBeGreaterThanOrEqual(100);
    for (const c of [...fixture.hand, ...fixture.cases]) {
      expect(c.old.includes("\r") || c.new.includes("\r")).toBe(false);
      const changes = ChangeSet.fromJSON(c.changes);
      expect(changes.length).toBe(c.old.length);
      expect(applied(c.old, changes)).toBe(c.new);
    }
  });
});

describe("the change of whole lines the page builds from two texts", () => {
  test("replaces whole changed lines and keeps whole lines, over every pair of the fixture", () => {
    let checked = 0;
    for (const [from, to] of PAIRS) {
      if (from === to) continue;
      const changes = lineChange(from, to);
      expect(applied(from, changes), JSON.stringify({ from, to })).toBe(to);
      expect(keptPartLines(from, changes), JSON.stringify({ from, to })).toEqual([]);
      checked += 1;
    }
    expect(checked, "the fixture's 199 changed pairs and the named ones").toBeGreaterThan(200);
  });

  test.each(Object.keys(SHAPES))("is checked over a changed pair with %s", (shape) => {
    expect(PAIRS.some(([old, now]) => old !== now && SHAPES[shape]!(old, now))).toBe(true);
  });
});
