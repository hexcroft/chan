/// Line helpers the document replica shares with the live session: the
/// whole-line change between two texts and the metric that decides whether
/// a reset merges or asks.

import { ChangeSet } from "@codemirror/state";
import { diff } from "@codemirror/merge";

/// Distinct lines a line diff tells apart, one UTF-16 code unit each: every
/// unit but the surrogates, which the diff does not cut between.
const LINE_IDS = 0x10000 - 0x800;

/// The runs of lines that differ between `a` and `b`, as line indices: the
/// hunks of a diff of the lines, each line read as one unit, or, where the
/// two texts hold more distinct lines than there are units, the one run
/// between the lines they begin with alike and the lines they end with alike.
export function changedLineRuns(a: readonly string[], b: readonly string[]): { fromA: number; toA: number; fromB: number; toB: number }[] {
  const ids = new Map<string, number>();
  const units = (lines: readonly string[]): string | null => {
    let out = "";
    for (const line of lines) {
      let id = ids.get(line);
      if (id === undefined) {
        id = ids.size;
        if (id >= LINE_IDS) return null;
        ids.set(line, id);
      }
      out += String.fromCharCode(id < 0xd800 ? id : id + 0x800);
    }
    return out;
  };
  const unitsA = units(a);
  const unitsB = unitsA === null ? null : units(b);
  if (unitsA !== null && unitsB !== null) return [...diff(unitsA, unitsB)];
  let head = 0;
  while (head < a.length && head < b.length && a[head] === b[head]) head += 1;
  let tail = 0;
  while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail += 1;
  return [{ fromA: head, toA: a.length - tail, fromB: head, toB: b.length - tail }];
}

/// The change from one text to another as whole changed lines, the shape
/// chan-server gives a text it learned whole (`synthetic_changes`): each run
/// of changed lines is replaced by the lines that take its place, and the
/// lines both texts hold alike are kept. It is what the session sends
/// wherever it knows an edit only as two texts: Overwrite server text, the
/// tab's text attached over a server text it descends from (`tryAttach`),
/// and an editor's text no collab carried while a push waited
/// (`attachAfterBatch`, a snapshot that rules the push out in `onSnapshot`).
/// A diff of characters keeps every character the two texts share: a line
/// typed above a line that begins alike goes as that line's first
/// characters and the rest, and another window's edit to the old line,
/// mapped over that, lands in the typed line. Here a changed line is sent
/// whole and a line the two texts hold alike is not sent again.
///
/// An edit built this way is still the difference of two texts, so the
/// session maps it under another writer's update only where that update
/// touches none of the lines it replaces (`touchesTextBuiltEdit`).
///
/// A line goes with the newline after it, and a run that reaches the end of
/// the text goes with the newline before each line, as the last line has
/// none after it.
export function lineChange(from: string, to: string): ChangeSet {
  const a = from.split("\n");
  const b = to.split("\n");
  const starts: number[] = [0];
  for (const line of a) starts.push(starts[starts.length - 1]! + line.length + 1);
  const specs: { from: number; to: number; insert: string }[] = [];
  for (const run of changedLineRuns(a, b)) {
    if (run.fromA === run.toA && run.fromB === run.toB) continue;
    if (run.toA < a.length) {
      specs.push({ from: starts[run.fromA]!, to: starts[run.toA]!,
        insert: b.slice(run.fromB, run.toB).map((line) => `${line}\n`).join("") });
      continue;
    }
    const added = b.slice(run.fromB);
    specs.push({ from: run.fromA > 0 ? starts[run.fromA]! - 1 : 0, to: from.length,
      insert: added.length === 0 ? "" : (run.fromA > 0 ? "\n" : "") + added.join("\n") });
  }
  return ChangeSet.of(specs, from.length);
}

/// A text's lines for counting, as an editor shows them: the empty string
/// past a final newline is no line, so `"a\n"` and `"a"` both hold one and
/// `""` holds none. `lineChange` and `merge3` keep the raw split instead,
/// since they must give the final newline back.
export function metricLines(t: string): string[] {
  if (t === "") return [];
  const lines = t.split("\n");
  if (t.endsWith("\n")) lines.pop();
  return lines;
}

export function lineCount(t: string): number {
  return metricLines(t).length;
}

/// The lines of `s` a reset to `n` keeps. Both sides are counted through
/// `metricLines`: the empty string past a final newline is no line, yet
/// left on either side it matches a line of the other (`"a\n"` to `"b\n"`
/// would keep it, `"a\nb\n\nc\nd"` to `"a\nb\n"` would keep the blank line)
/// and turns a reset that replaces most lines into a merge. Past the
/// distinct-line limit of `changedLineRuns` its one prefix/suffix run
/// undercounts, which can only turn a merge into a question.
export function keptLines(s: string, n: string): number {
  const a = metricLines(s);
  let replaced = 0;
  for (const run of changedLineRuns(a, metricLines(n))) replaced += run.toA - run.fromA;
  return a.length - replaced;
}
