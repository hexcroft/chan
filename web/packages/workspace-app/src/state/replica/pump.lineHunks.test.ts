// The server logs a whole-text replacement (an HTTP save, a change on disk, a reload from disk) as one change set of line hunks (fixtures/line-hunks/mapping.json; see `lines.hunks.test.ts`). This drives the change sets it logs, as `updates` frames, into a live pump whose replica holds one unconfirmed edit, pushed and not yet echoed, and reads the replica's text:
//   - named pairs, whose results are pinned here;
//   - generated pairs of short lines and of prose-length ones, whose lines are each unique within their text, so their hunks are known from how the pair was built (the fixture's `hunks`), not from the change set under test. A deletion removes the old text's own characters outside every hunk and leaves each hunk's new lines whole; the text of an insertion or a replacement lands whole where it was typed or, typed at a hunk, beside that hunk's new lines.

import { readFileSync } from "node:fs";
import { describe, expect, test } from "vitest";
import { L1, edit, live, load, rig, text } from "../../__tests__/replicaPump";

type Edit = { from: number; to: number; insert: string };
/// A hunk as its pair was built: the old text's range it replaces and the new lines that replace it.
type Hunk = [from: number, to: number, text: string];
type HandCase = { name: string; old: string; new: string; changes: unknown };
type Case = { old: string; new: string; changes: unknown; hunks: Hunk[] };

// Relative to the package directory vitest runs from.
const FIXTURE = "../../../fixtures/line-hunks/mapping.json";
const fixture = JSON.parse(readFileSync(FIXTURE, "utf8")) as { hand: HandCase[]; cases: Case[] };

/// The replica's text once `changes` arrives from the disk over its one unconfirmed edit `local`: the pump is live at `old`, the edit is made and pushed, and the `updates` frame lands before the push is echoed.
function carry(old: string, changes: unknown, local: Edit): string {
  const t = rig(load(old));
  const sock = live(t);
  edit(t, local);
  expect(sock.pushes(), "the edit is pushed and unconfirmed").toHaveLength(1);
  sock.deliver({ type: "updates", version: 1, epoch: L1, updates: [{ clientID: "$disk", changes }] });
  expect(t.host.r.question, "the change is taken with nothing asked").toBeNull();
  expect(t.host.r.stopped).toBeNull();
  t.pump.retire();
  return text(t);
}

function hand(name: string): HandCase {
  const found = fixture.hand.find((c) => c.name === name);
  if (!found) throw new Error(`no hand case named ${name}`);
  return found;
}

/// The old text in [start, end) less what `local` deletes there.
function keptBetween(old: string, start: number, end: number, local: Edit): string {
  const cutFrom = Math.min(Math.max(local.from, start), end);
  const cutTo = Math.min(Math.max(local.to, start), end);
  return old.slice(start, cutFrom) + old.slice(cutTo, end);
}

/// The texts the replica may hold once a writer's `hunks` arrive over `local`: the old text's own characters outside every hunk less what `local` deletes there, each hunk's new lines whole, and the text `local` types whole where it was typed or, typed at a hunk (at its edges included), on either side of that hunk's new lines.
function expected(old: string, hunks: Hunk[], local: Edit): string[] {
  const at = hunks.findIndex(([from, to]) => local.from >= from && local.from <= to);
  const segment = (start: number, end: number) =>
    at === -1 && local.from >= start && local.from <= end
      ? keptBetween(old, start, local.from, local) + local.insert + keptBetween(old, local.from, end, local)
      : keptBetween(old, start, end, local);
  const build = (before: boolean) => {
    let out = "";
    let pos = 0;
    hunks.forEach(([from, to, hunkText], i) => {
      out += segment(pos, from);
      if (i !== at) out += hunkText;
      else out += before ? local.insert + hunkText : hunkText + local.insert;
      pos = to;
    });
    return out + segment(pos, old.length);
  };
  return [...new Set([build(true), build(false)])];
}

/// Deterministic, so a red names the same edit on every run.
function rng(seed: number): (n: number) => number {
  let s = seed >>> 0;
  return (n) => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = s;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) % n;
  };
}

/// UTF-16 offsets that do not split a surrogate pair, as an edit's ends are.
function boundaries(s: string): number[] {
  const out: number[] = [];
  for (let i = 0; i <= s.length; i++) {
    const low = i < s.length && (s.charCodeAt(i) & 0xfc00) === 0xdc00;
    const high = i > 0 && (s.charCodeAt(i - 1) & 0xfc00) === 0xd800;
    if (!(low && high)) out.push(i);
  }
  return out;
}

/// An offset of `ends`, half the time within four units of an edge of one of `hunks`, so edits inside, across and over hunks all occur.
function pick(next: (n: number) => number, ends: number[], hunks: Hunk[]): number {
  if (hunks.length === 0 || next(2) === 0) return ends[next(ends.length)]!;
  const [from, to] = hunks[next(hunks.length)]!;
  const near = ends.filter((i) => i >= from - 4 && i <= to + 4);
  return near[next(near.length)]!;
}

function randomText(next: (n: number) => number): string {
  const pool = ["x", "Y", " ", "\u00e9", "\u6f22", "\u{1f600}", "\n"];
  let out = "";
  for (let i = 1 + next(3); i > 0; i--) out += pool[next(pool.length)];
  return out;
}

/// How `local` meets `hunks`, for the counts that keep a property from passing on edits that never reach a hunk.
function meets(hunks: Hunk[], local: Edit): "inside" | "across" | "over" | "outside" {
  for (const [from, to] of hunks) {
    if (from === to) continue;
    if (local.from >= from && local.to <= to) return "inside";
    if (local.from < from && local.to > to) return "over";
    if (local.from < to && local.to > from) return "across";
  }
  return "outside";
}

describe("a disk change of line hunks carried over a replica's unconfirmed edit", () => {
  test.each([
    // Deleting a line the writer changed: the writer's line stays whole and no two lines are joined.
    { name: "one changed line", local: { from: 2, to: 4, insert: "" }, result: "a\nB\nc\n" },
    { name: "two changed copies of a line", local: { from: 2, to: 4, insert: "" }, result: "a\nB\na\nB\n" },
    { name: "two lines changed at their end", local: { from: 2, to: 6, insert: "" }, result: "a\nbaz\nx\nbaz\nc\n" },
    { name: "a word inserted inside a line", local: { from: 2, to: 16, insert: "" }, result: "a\nthe quick brown fox\nnext\n" },
    // Deleting inside a line the writer dropped leaves the line the writer kept.
    { name: "a dropped first line", local: { from: 1, to: 3, insert: "" }, result: "foo2\n" },
    // A deletion inside the writer's changed line comes back, and an insertion there moves to the line's edge: no text is lost.
    { name: "a changed line between kept ones", local: { from: 5, to: 6, insert: "" }, result: "one\ntwo!\nthree\n" },
    { name: "a changed line between kept ones", local: { from: 5, to: 5, insert: "X" }, result: "one\ntwo!\nXthree\n" },
    // Edits outside every hunk land exactly.
    { name: "a changed line between kept ones", local: { from: 0, to: 2, insert: "" }, result: "e\ntwo!\nthree\n" },
    { name: "a changed line between kept ones", local: { from: 10, to: 10, insert: "Y" }, result: "one\ntwo!\nthYree\n" },
    // A replacement across the hunk's end: the part inside is consumed, the kept line loses what was deleted of it, the typed text lands beside the writer's line.
    { name: "a changed line between kept ones", local: { from: 6, to: 9, insert: "Z" }, result: "one\ntwo!\nZhree\n" },
    { name: "a last line with no newline", local: { from: 2, to: 3, insert: "" }, result: "a\nc" },
    { name: "an added line", local: { from: 0, to: 1, insert: "A" }, result: "A\nb\n" },
    // An edit on the line kept between two hunks lands exactly.
    { name: "two changed copies of a line", local: { from: 4, to: 5, insert: "" }, result: "a\nB\n\nB\n" },
    // A long line edited in place is replaced whole, never trimmed to the writer's word: deleting the old line takes nothing of the new one.
    {
      name: "a long line edited in place",
      local: { from: 2, to: 35, insert: "" },
      result: "a\nthe quick brown fox jumps over the dog\nnext\n",
    },
    // Two long lines changed at their inner ends keep the short line between them retained, so a deletion there lands.
    {
      name: "two long lines changed around a short one",
      local: { from: 66, to: 71, insert: "" },
      result:
        "A line of prose that runs on for about sixty characters, OK.\nkeep line\nSo does this one, which the writer edits at its very start.\n",
    },
    // A last line with no newline is kept when a line is added after it or removed from after it, so an edit inside it lands exactly.
    { name: "a line added after a last line with no newline", local: { from: 4, to: 4, insert: "X" }, result: "a\nboXb\nc" },
    { name: "a line added after a last line with no newline", local: { from: 3, to: 4, insert: "" }, result: "a\nbb\nc" },
    { name: "the line after a last one removed, leaving no newline", local: { from: 4, to: 4, insert: "X" }, result: "a\nboXb" },
    { name: "the line after a last one removed, leaving no newline", local: { from: 3, to: 4, insert: "" }, result: "a\nbb" },
    {
      name: "a line changed and one added after a last line with no newline",
      local: { from: 4, to: 4, insert: "X" },
      result: "a\nboXb\nc",
    },
    { name: "a line changed and a newline added after the last line", local: { from: 4, to: 4, insert: "X" }, result: "a\nboXb\n" },
  ])("$name, from $local.from to $local.to typing $local.insert", ({ name, local, result }) => {
    const c = hand(name);
    expect(carry(c.old, c.changes, local)).toBe(result);
  });

  test("a deletion keeps every new line whole and deletes only the old text's own characters", () => {
    const next = rng(0xde1e7e);
    const counts = { inside: 0, across: 0, over: 0, outside: 0 };
    for (const c of fixture.cases) {
      const ends = boundaries(c.old);
      for (let round = 0; round < 12; round++) {
        const a = pick(next, ends, c.hunks);
        const b = pick(next, ends, c.hunks);
        if (a === b) continue;
        const local = { from: Math.min(a, b), to: Math.max(a, b), insert: "" };
        expect(expected(c.old, c.hunks, local), JSON.stringify({ c, local })).toContain(carry(c.old, c.changes, local));
        counts[meets(c.hunks, local)] += 1;
      }
    }
    expect(counts.inside).toBeGreaterThan(30);
    expect(counts.across).toBeGreaterThan(100);
    expect(counts.over).toBeGreaterThan(50);
    expect(counts.outside).toBeGreaterThan(100);
  });

  test("an insertion lands whole where it was typed, or beside a hunk's new lines when typed at it", () => {
    const next = rng(0x1225e7);
    let atHunk = 0;
    let outside = 0;
    for (const c of fixture.cases) {
      const ends = boundaries(c.old);
      for (let round = 0; round < 6; round++) {
        const pos = pick(next, ends, c.hunks);
        const local = { from: pos, to: pos, insert: randomText(next) };
        expect(expected(c.old, c.hunks, local), JSON.stringify({ c, local })).toContain(carry(c.old, c.changes, local));
        if (c.hunks.some(([from, to]) => pos >= from && pos <= to)) atHunk += 1;
        else outside += 1;
      }
    }
    expect(atHunk).toBeGreaterThan(150);
    expect(outside).toBeGreaterThan(150);
  });

  test("a replacement deletes as a deletion does and lands its text as an insertion does", () => {
    const next = rng(0x5e7ace);
    const counts = { inside: 0, across: 0, over: 0, outside: 0 };
    for (const c of fixture.cases) {
      const ends = boundaries(c.old);
      for (let round = 0; round < 6; round++) {
        const a = pick(next, ends, c.hunks);
        const b = pick(next, ends, c.hunks);
        if (a === b) continue;
        const local = { from: Math.min(a, b), to: Math.max(a, b), insert: randomText(next) };
        expect(expected(c.old, c.hunks, local), JSON.stringify({ c, local })).toContain(carry(c.old, c.changes, local));
        counts[meets(c.hunks, local)] += 1;
      }
    }
    expect(counts.inside).toBeGreaterThan(30);
    expect(counts.across).toBeGreaterThan(80);
    expect(counts.outside).toBeGreaterThan(80);
  });
});
