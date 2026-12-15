/// A three-way merge of whole lines, for a reset that finds both the page
/// and the server moved on from the text they last agreed on.

import { changedLineRuns } from "./lines";

/// A run of base lines one side replaced, with that side's lines.
interface Hunk {
  fromA: number;
  toA: number;
  fromB: number;
  toB: number;
  lines: readonly string[];
  mine: boolean;
}

/// Merges `mine` and `theirs`, both descended from `base`, line by line.
/// Each side's changed runs against `base` are its hunks; hunks that
/// overlap, touch, or insert at one line interact, and interacting hunks
/// form one cluster across both sides, transitively. A cluster one side
/// alone changed takes that side's lines; one both changed takes their
/// common lines when they agree and otherwise counts as a conflict and
/// takes mine, so `text` is the merge with every conflict resolved to mine.
/// Touching hunks conflict because an edit beside another's edit may
/// depend on it, and nothing here can tell. Alike blocks can misplace an
/// edit; no line is dropped or doubled.
///
/// The raw split keeps a final newline as an empty last line, so an edit
/// to it merges and round-trips like any other line.
export function merge3(base: string, mine: string, theirs: string): { text: string; conflicts: number } {
  const b = base.split("\n");
  const hunks = [...sideHunks(b, mine.split("\n"), true), ...sideHunks(b, theirs.split("\n"), false)]
    .sort((x, y) => x.fromA - y.fromA);
  const out: string[] = [];
  let conflicts = 0;
  let at = 0;
  for (let i = 0; i < hunks.length;) {
    // Sorted by start, a hunk interacts with the open cluster exactly when
    // it starts at or before the furthest end seen in it.
    const from = hunks[i]!.fromA;
    let to = hunks[i]!.toA;
    let j = i + 1;
    while (j < hunks.length && hunks[j]!.fromA <= to) to = Math.max(to, hunks[j++]!.toA);
    const cluster = hunks.slice(i, j);
    i = j;
    push(out, b, at, from);
    at = to;
    const mineHunks = cluster.filter((h) => h.mine);
    const theirsHunks = cluster.filter((h) => !h.mine);
    const mineLines = mineHunks.length === 0 ? null : over(b, from, to, mineHunks);
    const theirsLines = theirsHunks.length === 0 ? null : over(b, from, to, theirsHunks);
    if (mineLines !== null && theirsLines !== null && !sameLines(mineLines, theirsLines)) conflicts += 1;
    const taken = mineLines ?? theirsLines!;
    push(out, taken, 0, taken.length);
  }
  push(out, b, at, b.length);
  return { text: out.join("\n"), conflicts };
}

/// One side's hunks against `base`. The distinct-line fallback of
/// `changedLineRuns` gives one empty run for texts that are alike, which
/// changes nothing and would otherwise cluster with a real hunk at its line.
function sideHunks(base: readonly string[], lines: readonly string[], mine: boolean): Hunk[] {
  return changedLineRuns(base, lines)
    .filter((run) => run.fromA !== run.toA || run.fromB !== run.toB)
    .map((run) => ({ ...run, lines, mine }));
}

/// The base lines `from` to `to` with one side's hunks in that span applied,
/// so base lines inside the span that the side left alone are kept.
function over(base: readonly string[], from: number, to: number, hunks: readonly Hunk[]): string[] {
  const out: string[] = [];
  let at = from;
  for (const h of hunks) {
    push(out, base, at, h.fromA);
    push(out, h.lines, h.fromB, h.toB);
    at = h.toA;
  }
  push(out, base, at, to);
  return out;
}

// A loop rather than a spread: a spread passes every line as an argument,
// which overflows the stack on a text of a few hundred thousand lines.
function push(out: string[], lines: readonly string[], from: number, to: number): void {
  for (let i = from; i < to; i += 1) out.push(lines[i]!);
}

function sameLines(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((line, i) => line === b[i]);
}
