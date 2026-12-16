import { describe, expect, test } from "vitest";
import { ChangeSet, Text } from "@codemirror/state";
import { deletesOnly, keptLines, lineChange, lineCount, metricLines, narrowPerHunk, textChange } from "./lines";

function doc(s: string): Text {
  return Text.of(s.split("\n"));
}

function applied(from: string, to: string): string {
  return lineChange(from, to).apply(doc(from)).toString();
}

/// The spans of a text, all of one composition.
function tagged(composition: string, ...spans: Array<[number, number]>): { from: number; to: number; composition: string }[] {
  return spans.map(([from, to]) => ({ from, to, composition }));
}

/// The text after `change` and then a cancel of `spans` of `from`, as
/// `change` maps them.
function cancelled(from: string, change: ChangeSet, spans: readonly { from: number; to: number }[]): string {
  return ChangeSet.of(spans.map((s) => ({ from: s.from, to: s.to })), from.length).map(change).apply(change.apply(doc(from))).toString();
}

// A reset asks rather than merges when fewer than half of the synced
// text's lines survive into the server's text.
function asks(s: string, n: string): boolean {
  return 2 * keptLines(s, n) < lineCount(s);
}

// More distinct lines than `changedLineRuns` can tell apart, so it falls
// back to one run between the alike prefix and the alike suffix.
const MANY = Array.from({ length: 70_000 }, (_, i) => `line ${i}`);

describe("lineChange", () => {
  test.each([
    ["an edited line, both ending in a newline", "a\nb\nc\n", "a\nB\nc\n"],
    ["an edited line, neither ending in a newline", "a\nb\nc", "a\nB\nc"],
    ["a line appended without a final newline", "a\nb\nc", "a\nb\nc\nd"],
    ["a final newline added", "a\nb", "a\nb\n"],
    ["a final newline removed", "a\nb\n", "a\nb"],
    ["the first line removed", "a\nb\nc\n", "b\nc\n"],
    ["the last line removed", "a\nb\nc", "a\nb"],
    ["lines inserted in the middle", "a\nd\n", "a\nb\nc\nd\n"],
    ["an empty text filled", "", "a\nb\n"],
    ["a text emptied", "a\nb\n", ""],
    ["two empty texts", "", ""],
    ["an empty text to a newline", "", "\n"],
    ["a newline to an empty text", "\n", ""],
    ["repeated lines reordered", "x\nx\nx\ny\nx\n", "x\ny\nx\nx\nx\n"],
    ["a repeated line dropped", "a\na\na", "a\na"],
    ["blank lines dropped", "\n\n\n", "\n"],
    ["repeated lines with a new one between", "a\na\na\na\n", "a\na\nb\na\na\n"],
  ])("round-trips %s", (_name, from, to) => {
    expect(applied(from, to)).toBe(to);
  });

  test("round-trips past the distinct-line limit", () => {
    const from = MANY.join("\n");
    const edited = [...MANY];
    edited[100] = "first edit";
    edited[69_000] = "second edit";
    const to = edited.join("\n");
    expect(applied(from, to)).toBe(to);
  });
});

describe("line metric", () => {
  test("metricLines drops the empty string past a final newline", () => {
    expect(metricLines("")).toEqual([]);
    expect(metricLines("a")).toEqual(["a"]);
    expect(metricLines("a\n")).toEqual(["a"]);
    expect(metricLines("a\nb\n")).toEqual(["a", "b"]);
    expect(metricLines("a\n\n")).toEqual(["a", ""]);
    expect(metricLines("\n")).toEqual([""]);
    expect(metricLines("a\n\nb")).toEqual(["a", "", "b"]);
  });

  test("lineCount counts lines as an editor shows them", () => {
    expect(lineCount("")).toBe(0);
    expect(lineCount("a\n")).toBe(1);
    expect(lineCount("a")).toBe(1);
    expect(lineCount("a\nb\n")).toBe(2);
    expect(lineCount("\n")).toBe(1);
  });

  test("a final newline on either side matches no line of the other", () => {
    const s = "a\nb\n\nc\nd";
    expect(lineCount(s)).toBe(5);
    expect(keptLines(s, "a\nb\n")).toBe(2);
    expect(asks(s, "a\nb\n")).toBe(true);
    expect(lineCount("\n")).toBe(1);
    expect(keptLines("\n", "")).toBe(0);
    expect(asks("\n", "")).toBe(true);
    expect(keptLines("a\n", "b\n")).toBe(0);
    expect(asks("a\n", "b\n")).toBe(true);
  });

  test("exactly half kept merges, one line fewer asks", () => {
    const s = "a\nb\nc\nd\n";
    expect(keptLines(s, "a\nb\nX\nY\n")).toBe(2);
    expect(asks(s, "a\nb\nX\nY\n")).toBe(false);
    expect(keptLines(s, "a\nX\nY\nZ\n")).toBe(1);
    expect(asks(s, "a\nX\nY\nZ\n")).toBe(true);
  });

  test("an empty synced text keeps nothing and still merges", () => {
    expect(keptLines("", "a\nb\n")).toBe(0);
    expect(asks("", "a\nb\n")).toBe(false);
  });

  test("lines only added are all kept", () => {
    expect(keptLines("a\nb\n", "a\nx\nb\ny\n")).toBe(2);
    expect(keptLines("a\nb\n", "a\nb\n")).toBe(2);
  });

  test("past the distinct-line limit kept lines come from the alike prefix and suffix", () => {
    const s = `${MANY.join("\n")}\n`;
    expect(keptLines(s, s)).toBe(70_000);
    const one = [...MANY];
    one[100] = "edited";
    expect(keptLines(s, `${one.join("\n")}\n`)).toBe(69_999);
    const two = [...one];
    two[69_000] = "edited too";
    // One run from line 100 through line 69,000 is replaced: an
    // undercount, which can only turn a merge into a question.
    expect(keptLines(s, `${two.join("\n")}\n`)).toBe(100 + 999);
  });
});

// Half of a surrogate pair with no partner beside it.
const LONE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

// Every hunk of `change` over `from`, as the slice it deletes and the text
// it inserts.
function hunks(change: ChangeSet, from: string): { deleted: string; inserted: string }[] {
  const out: { deleted: string; inserted: string }[] = [];
  change.iterChanges((fromA, toA, _fromB, _toB, inserted) => {
    out.push({ deleted: from.slice(fromA, toA), inserted: inserted.toString() });
  });
  return out;
}

// The ranges the editor's strip command deletes: each line's trailing run
// of spaces and tabs.
function trailingWhitespaceRanges(text: string): { from: number; to: number; insert: string }[] {
  const ranges: { from: number; to: number; insert: string }[] = [];
  let start = 0;
  for (const line of text.split("\n")) {
    const match = /[ \t]+$/.exec(line);
    if (match) ranges.push({ from: start + match.index, to: start + line.length, insert: "" });
    start += line.length + 1;
  }
  return ranges;
}

// A small deterministic generator, so a failing case reproduces.
function seeded(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

// Pieces that repeat lines, blank lines and trailing spaces, and pairs
// that share their high or their low half.
const PIECES = ["a", "b", "x", " ", "\n", "\n", "\uD83D\uDE00", "\uD83D\uDE01", "\uD83C\uDE00"];

function randomText(next: () => number, most: number): string {
  let out = "";
  const n = Math.floor(next() * (most + 1));
  for (let i = 0; i < n; i += 1) out += PIECES[Math.floor(next() * PIECES.length)];
  return out;
}

describe("textChange", () => {
  test.each([
    ["a whitespace-only line above a blank line", "  \n\nanihb "],
    ["a repeated line ending in a space", "x \nx\nanihb "],
    ["a repeated marker ending in a space", "- \n-\nanihb "],
  ])("stripping trailing whitespace below %s deletes only each line's end", (_name, from) => {
    const to = from.replace(/[ \t]+$/gm, "");
    const change = textChange(from, to);
    expect(change.toJSON()).toEqual(ChangeSet.of(trailingWhitespaceRanges(from), from.length).toJSON());
    expect(deletesOnly(change)).toBe(true);
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  test("the strip below a whitespace-only line deletes exactly that line's spaces and the last space", () => {
    const change = textChange("  \n\nanihb ", "\n\nanihb");
    expect(change.toJSON()).toEqual([[2], 7, [1]]);
  });

  test("a whole line replaced by itself with a letter before it inserts only the letter", () => {
    const change = textChange("anihb ", "Zanihb ");
    expect(change.toJSON()).toEqual([[0, "Z"], 6]);
    expect(change.apply(doc("anihb ")).toString()).toBe("Zanihb ");
  });

  test("an edit on one line of many touches only that line's changed characters", () => {
    const from = "one\nhello world\nthree";
    const to = "one\nhello there world\nthree";
    const change = textChange(from, to);
    expect(change.toJSON()).toEqual([10, [0, "there "], 11]);
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  test("lines inserted between kept lines are one insertion", () => {
    const change = textChange("a\nd\n", "a\nb\nc\nd\n");
    expect(change.toJSON()).toEqual([2, [0, "b", "c", ""], 2]);
    expect(change.apply(doc("a\nd\n")).toString()).toBe("a\nb\nc\nd\n");
  });

  test("a line deleted between kept lines is one deletion", () => {
    const change = textChange("a\nb\nc\n", "a\nc\n");
    expect(change.toJSON()).toEqual([2, [2], 2]);
    expect(deletesOnly(change)).toBe(true);
    expect(change.apply(doc("a\nb\nc\n")).toString()).toBe("a\nc\n");
  });

  test("a line appended at the end inserts its newline and text after the last line", () => {
    const change = textChange("a\nb", "a\nb\nc");
    expect(change.toJSON()).toEqual([3, [0, "", "c"]]);
    expect(change.apply(doc("a\nb")).toString()).toBe("a\nb\nc");
  });

  test("a run with more new lines than old narrows over its whole span", () => {
    const from = "keep\nabc\nend";
    const to = "keep\nabXc\nnew\nend";
    const change = textChange(from, to);
    expect(change.toJSON()).toEqual([7, [1, "Xc", "new"], 4]);
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  test("a run as long on both sides narrows line by line when the line count changes elsewhere", () => {
    const from = "x\nfoo bar\ny";
    const to = "x\nfoo baz\ny\nz";
    const change = textChange(from, to);
    expect(change.toJSON()).toEqual([8, [1, "z"], 2, [0, "", "z"]]);
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  test.each([
    ["a pair whose low half changes", "\uD83D\uDE00", "\uD83D\uDE01", [[2, "\uD83D\uDE01"]]],
    ["a pair inserted before a pair with the same high half", "\uD83D\uDE00", "\uD83D\uDE01\uD83D\uDE00", [[0, "\uD83D\uDE01"], 2]],
    ["a pair whose high half changes before an alike low half", "a\uD83C\uDE00b", "a\uD83D\uDE00b", [1, [2, "\uD83D\uDE00"], 1]],
    ["a pair whose low half changes with a line added below it", "k\n\uD83D\uDE00", "k\n\uD83D\uDE01\nm", [2, [2, "\uD83D\uDE01", "m"]]],
    ["a pair whose high half changes with a line added above it", "k\n\uD83C\uDE00", "k\nm\n\uD83D\uDE00", [2, [2, "m", "\uD83D\uDE00"]]],
  ])("%s keeps every pair whole", (_name, from, to, json) => {
    const change = textChange(from, to);
    expect(change.toJSON()).toEqual(json);
    for (const hunk of hunks(change, from)) {
      expect(hunk.deleted).not.toMatch(LONE);
      expect(hunk.inserted).not.toMatch(LONE);
    }
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  test.each([
    ["the old text", "a\r\nb", "a\nb"],
    ["the new text", "a\nb", "a\r\nb"],
    ["a lone carriage return", "a\rb", "a\rb"],
  ])("a carriage return in %s throws", (_name, from, to) => {
    expect(() => textChange(from, to)).toThrow(TypeError);
  });

  test("equal texts give an empty change", () => {
    expect(textChange("a\nb", "a\nb").empty).toBe(true);
    expect(textChange("", "").empty).toBe(true);
  });
});

describe("narrowPerHunk", () => {
  test("a hunk on each side of kept text stays two hunks with that text kept", () => {
    const old = doc("hello nihworld composition line");
    const change = ChangeSet.of([{ from: 4, to: 6, insert: "ZZ" }, { from: 9, to: 11 }], old.length);
    const narrowed = narrowPerHunk(change, old);
    expect(narrowed.toJSON()).toEqual(change.toJSON());
    expect(narrowed.apply(old).toString()).toBe("hellZZnihrld composition line");
  });

  test("a whole-line hunk narrows to the characters that differ", () => {
    const old = doc("top\nanihb \nend");
    const change = ChangeSet.of([{ from: 4, to: 11, insert: "Zanihb \n" }], old.length);
    const narrowed = narrowPerHunk(change, old);
    expect(narrowed.toJSON()).toEqual([4, [0, "Z"], 10]);
    expect(narrowed.apply(old).toString()).toBe("top\nZanihb \nend");
  });

  test("a hunk over an old line that holds a carriage return throws, as textChange does for a text with one", () => {
    const old = Text.of(["a\rb", "c"]);
    expect(() => narrowPerHunk(ChangeSet.of([{ from: 0, to: 3, insert: "x" }], old.length), old)).toThrow(TypeError);
  });

  test("a hunk whose inserted text holds a carriage return inside a line throws", () => {
    const old = doc("ab");
    // A `Text` built from lines keeps a `\r` inside one, and a change
    // inserts it as it is.
    const change = ChangeSet.of([{ from: 1, insert: Text.of(["x\ry"]) }], old.length);
    expect(change.apply(old).toString()).toBe("ax\ryb");
    expect(() => narrowPerHunk(change, old)).toThrow(TypeError);
    expect(() => narrowPerHunk(change, old, [{ from: 0, to: 1 }])).toThrow(TypeError);
  });

  test("hunks that only delete stay deletion-only", () => {
    const old = doc("a  \nb \nc");
    const change = ChangeSet.of([{ from: 1, to: 3 }, { from: 5, to: 6 }], old.length);
    const narrowed = narrowPerHunk(change, old);
    expect(narrowed.toJSON()).toEqual(change.toJSON());
    expect(deletesOnly(narrowed)).toBe(true);
  });

  test("random texts and changes give the same text narrowed as whole", () => {
    const next = seeded(0x5eed);
    for (let round = 0; round < 400; round += 1) {
      const a = randomText(next, 12);
      const b = randomText(next, 12);
      const change = textChange(a, b);
      expect(change.length).toBe(a.length);
      expect(change.apply(doc(a)).toString()).toBe(b);
      for (const hunk of hunks(change, a)) {
        expect(hunk.deleted).not.toMatch(LONE);
        expect(hunk.inserted).not.toMatch(LONE);
      }

      const old = doc(a);
      const specs: { from: number; to: number; insert: string }[] = [];
      let at = 0;
      while (at <= old.length && specs.length < 3) {
        const from = at + Math.floor(next() * (old.length - at + 1));
        const to = from + Math.floor(next() * (old.length - from + 1) * next());
        specs.push({ from, to, insert: randomText(next, 4) });
        at = to + 1;
      }
      const engine = ChangeSet.of(specs, old.length);
      const narrowed = narrowPerHunk(engine, old);
      expect(narrowed.length).toBe(old.length);
      expect(narrowed.apply(old).toString()).toBe(engine.apply(old).toString());
    }
  });
});

describe("textChange around live preedits", () => {
  // `anihb` with the preedit `nih` at [1, 4).
  const P = [{ from: 1, to: 4 }];

  test("a line replaced whole keeps a preedit whose text it holds once, and changes each side alone", () => {
    expect(textChange("anihb", "ZanihbX").toJSON()).toEqual([[5, "ZanihbX"]]);
    const change = textChange("anihb", "ZanihbX", P);
    expect(change.toJSON()).toEqual([[0, "Z"], 5, [0, "X"]]);
    expect(change.apply(doc("anihb")).toString()).toBe("ZanihbX");
  });

  test("a preedit the narrowed change keeps whole, or only deletes from, is mapped as without it", () => {
    for (const [from, to] of [["anihb", "Zanihb"], ["anihb", "anib"], ["anihb ", "anihb"], ["anihb", "nihb"]]) {
      expect(textChange(from, to, P).toJSON()).toEqual(textChange(from, to).toJSON());
    }
  });

  test("an insertion inside a preedit that deletes none of it is mapped as without it", () => {
    expect(textChange("anihb", "anXihb", P).toJSON()).toEqual([2, [0, "X"], 3]);
    // A hunk that replaces text on another line leaves it so too.
    expect(textChange("anihb\nx", "anXihb\ny", P).toJSON()).toEqual([2, [0, "X"], 4, [1, "y"]]);
    const old = doc("top\nanihb\nend");
    const change = ChangeSet.of([{ from: 4, to: 10, insert: "anXihb\n" }], old.length);
    const narrowed = narrowPerHunk(change, old, [{ from: 5, to: 8 }]);
    expect(narrowed.toJSON()).toEqual([6, [0, "X"], 7]);
    expect(narrowed.apply(old).toString()).toBe("top\nanXihb\nend");
  });

  test.each([
    ["absent from the new text", "anihb", "aXb", [1, [3, "X"], 1]],
    ["absent from the new text, only its middle replaced", "anihb", "anXhb", [1, [3, "nXh"], 1]],
    ["twice in the new text", "anihb", "nihZanihbX", [[5, "nihZanihbX"]]],
    ["twice in the new text, overlapping", "xaay", "ZaaaX", [[4, "ZaaaX"]]],
  ])("a preedit whose text is %s is replaced whole", (_name, from, to, json) => {
    const spans = from === "xaay" ? [{ from: 1, to: 3 }] : P;
    const change = textChange(from, to, spans);
    expect(change.toJSON()).toEqual(json);
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  test("each of two preedits is kept where its text occurs once", () => {
    // `xniHyzkaWq` with the preedits `niH` at [1, 4) and `kaW` at [6, 9).
    const from = "xniHyzkaWq";
    const to = "AniHBCkaWD";
    const change = textChange(from, to, [{ from: 1, to: 4 }, { from: 6, to: 9 }]);
    expect(change.toJSON()).toEqual([[1, "A"], 3, [2, "BC"], 3, [1, "D"]]);
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  describe("two preedits side by side, `nih` at [1, 4) and `ka` at [4, 6) in `anihkab`", () => {
    const SIDE = [{ from: 1, to: 4 }, { from: 4, to: 6 }];

    test("each is mapped on its own: `ka` occurs once and is kept though `nih` is gone", () => {
      for (const spans of [SIDE, [...SIDE].reverse()]) {
        const change = textChange("anihkab", "ZaXkabY", spans);
        expect(change.toJSON()).toEqual([[4, "ZaX"], 3, [0, "Y"]]);
        expect(change.apply(doc("anihkab")).toString()).toBe("ZaXkabY");
      }
      const old = doc("anihkab");
      const engine = ChangeSet.of([{ from: 0, to: 7, insert: "ZaXkabY" }], old.length);
      expect(narrowPerHunk(engine, old, SIDE).toJSON()).toEqual([[4, "ZaX"], 3, [0, "Y"]]);
    });

    test("a replacement of one leaves the other whole", () => {
      const change = textChange("anihkab", "aXkab", SIDE);
      expect(change.toJSON()).toEqual([1, [3, "X"], 3]);
      expect(change.apply(doc("anihkab")).toString()).toBe("aXkab");
    });
  });

  describe("one composition split by another writer's `X`, `n` at [1, 2) and `ih` at [3, 5) in `anXihb`", () => {
    const split = (composition?: unknown) => [{ from: 1, to: 2, composition }, { from: 3, to: 5, composition }];
    /// The text after `change` and then the composition's cancel, which
    /// deletes its spans of `anXihb` as `change` maps them.
    const cancelled = (change: ChangeSet): string =>
      ChangeSet.of([{ from: 1, to: 2 }, { from: 3, to: 5 }], 6).map(change).apply(change.apply(doc("anXihb"))).toString();

    // `n` occurs once in the new text with no `ih` after it, or `ih` once
    // with no `n` before it. The last two columns are the change and the
    // text a cancel leaves when the spans name no composition.
    const CHANCE: Array<[string, unknown, unknown, string]> = [
      ["aXihb_n", [1, [5, "Xihb_n"]], [1, [0, "Xihb_"], 1, [4]], "aXihb_"],
      ["aXihbn", [1, [5, "Xihbn"]], [1, [0, "Xihb"], 1, [4]], "aXihb"],
      ["ihXbn", [[6, "ihXbn"]], [[1, "ihXb"], 1, [4]], "ihXb"],
    ];

    test.each(CHANCE)("a piece that %s holds once by chance, with its other piece not on its side, is replaced with the hunk around it, and a cancel leaves exactly the new text", (to, json) => {
      const change = textChange("anXihb", to, split("c"));
      expect(change.toJSON()).toEqual(json);
      expect(change.apply(doc("anXihb")).toString()).toBe(to);
      expect(cancelled(change)).toBe(to);
    });

    test("both pieces found in order are each kept in place, as for spans that name no composition", () => {
      const change = textChange("anXihb", "ZanQihbY", split("c"));
      expect(change.toJSON()).toEqual([[0, "Z"], 2, [1, "Q"], 3, [0, "Y"]]);
      expect(textChange("anXihb", "ZanQihbY", split()).toJSON()).toEqual(change.toJSON());
      expect(cancelled(change)).toBe("ZaQbY");
    });

    // A guard: spans that name no composition are each searched alone, so
    // the occurrence found by chance is kept and a cancel deletes it.
    test.each(CHANCE)("naming no composition, the piece that %s holds once is kept there", (to, _json, untagged, left) => {
      const change = textChange("anXihb", to, split());
      expect(change.toJSON()).toEqual(untagged);
      expect(change.apply(doc("anXihb")).toString()).toBe(to);
      expect(cancelled(change)).toBe(left);
    });
  });

  test("a split composition after another composition kept in place still needs its other pieces found", () => {
    // In `kaanXihb` one composition holds `ka`, another `n` and `ih`, split
    // by `X`. `QkaXihb_n` holds `ka` once, so it is kept; after it `n`
    // occurs once with no `ih` following, so the rest is replaced whole,
    // and a cancel of `n` and `ih` leaves exactly the new text.
    const spans = [{ from: 0, to: 2, composition: "c2" }, { from: 3, to: 4, composition: "c1" }, { from: 5, to: 7, composition: "c1" }];
    const change = textChange("kaanXihb", "QkaXihb_n", spans);
    expect(change.toJSON()).toEqual([[0, "Q"], 2, [6, "Xihb_n"]]);
    expect(change.apply(doc("kaanXihb")).toString()).toBe("QkaXihb_n");
    const cancel = ChangeSet.of([{ from: 3, to: 4 }, { from: 5, to: 7 }], 8);
    expect(cancel.map(change).apply(change.apply(doc("kaanXihb"))).toString()).toBe("QkaXihb_n");
  });

  test("a span joined from overlapping spans of two compositions needs no other span of either found", () => {
    // In `anXb` one composition holds `an` and `b`, another `n`. Joined,
    // `an` belongs to neither, so it is kept where `Qan` holds it once
    // though `b` is gone.
    const spans = [{ from: 0, to: 2, composition: "c2" }, { from: 1, to: 2, composition: "c1" }, { from: 3, to: 4, composition: "c2" }];
    const change = textChange("anXb", "Qan", spans);
    expect(change.toJSON()).toEqual([[0, "Q"], 2, [2]]);
    expect(change.apply(doc("anXb")).toString()).toBe("Qan");
  });

  describe("a split composition placed whole", () => {
    test.each([
      ["in another order", "anXiYhb", tagged("c", [1, 2], [3, 4], [5, 6]), "ZnhiYb", [[6, "ZnhiY"], 1]],
      ["only by sharing one occurrence", "anXiYib", tagged("c", [1, 2], [3, 4], [5, 6]), "ZniYb", [[6, "ZniY"], 1]],
      ["in order in more than one way", "anXnb", tagged("c", [1, 2], [3, 4]), "ZannnbY", [[5, "ZannnbY"]]],
    ])("pieces that stand %s are replaced with the hunk around them, and a cancel leaves exactly the new text", (_how, from, spans, to, json) => {
      const change = textChange(from, to, spans);
      expect(change.toJSON()).toEqual(json);
      expect(change.apply(doc(from)).toString()).toBe(to);
      expect(cancelled(from, change, spans)).toBe(to);
    });

    test("repeated pieces that stand in order in exactly one way are each kept in place", () => {
      const spans = tagged("c", [1, 2], [3, 4]);
      const change = textChange("anXnb", "ZannbY", spans);
      expect(change.toJSON()).toEqual([[0, "Z"], 2, [1], 2, [0, "Y"]]);
      expect(cancelled("anXnb", change, spans)).toBe("ZabY");
    });

    test("a composition kept inside one that cannot be placed leaves that one replaced on both sides of it", () => {
      // `ka` of one composition between `n` and `ih` of another; `ZnQkaRb`
      // holds `ka` once and no `ih`.
      const outer = tagged("c1", [1, 2], [4, 6]);
      const inner = tagged("c2", [2, 4]);
      const change = textChange("ankaihb", "ZnQkaRb", [...outer, ...inner]);
      expect(change.toJSON()).toEqual([[2, "ZnQ"], 2, [2, "R"], 1]);
      expect(cancelled("ankaihb", change, outer)).toBe("ZnQkaRb");
      expect(cancelled("ankaihb", change, inner)).toBe("ZnQRb");
    });

    test("a composition placed in more than one way is placed again once a composition kept inside it leaves one", () => {
      // `ZanQkaRnihb` holds `n` before `ih` twice, but only one `n` before
      // `ka`, which is kept first.
      const outer = tagged("c1", [1, 2], [4, 6]);
      const inner = tagged("c2", [2, 4]);
      const change = textChange("ankaihb", "ZanQkaRnihb", [...outer, ...inner]);
      expect(change.toJSON()).toEqual([[0, "Z"], 2, [0, "Q"], 2, [0, "Rn"], 3]);
      expect(cancelled("ankaihb", change, outer)).toBe("ZaQkaRnb");
      expect(cancelled("ankaihb", change, inner)).toBe("ZanQRnihb");
    });

    test("a piece the change leaves untouched counts where the change puts it, though its text recurs elsewhere", () => {
      // `ih` stands where the change leaves it on the first line, and the
      // second line gains another `ih`.
      const spans = tagged("c", [1, 2], [3, 5]);
      const change = textChange("anXihb\nq", "nZXihb\nih", spans);
      expect(change.toJSON()).toEqual([[1], 1, [0, "Z"], 5, [1, "ih"]]);
      expect(cancelled("anXihb\nq", change, spans)).toBe("ZXb\nih");
    });
  });

  test("a preedit over several lines of a hunk keeps the lines around it narrowed", () => {
    const from = "top \nanihb\nend ";
    const to = "top\nZanihbX\nend";
    const change = textChange(from, to, [{ from: 6, to: 9 }]);
    expect(change.toJSON()).toEqual([3, [1], 1, [0, "Z"], 5, [0, "X"], 4, [1]]);
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  test("a preedit's cut that would split a surrogate pair is replaced whole", () => {
    // The pair at [1, 3); a preedit span starting inside it.
    const from = "a\uD83D\uDE00nb";
    const to = "Za\uD83D\uDE00nbX";
    const change = textChange(from, to, [{ from: 2, to: 4 }]);
    for (const hunk of hunks(change, from)) {
      expect(hunk.deleted).not.toMatch(LONE);
      expect(hunk.inserted).not.toMatch(LONE);
    }
    expect(change.apply(doc(from)).toString()).toBe(to);
  });

  test("random texts and preedits give the new text, keep pairs whole, and never replace part of a lone preedit", () => {
    const next = seeded(0xbeef);
    for (let round = 0; round < 600; round += 1) {
      const a = randomText(next, 12);
      const b = next() < 0.5 ? randomText(next, 12) : `${randomText(next, 2)}${a}${randomText(next, 2)}`;
      const spans: { from: number; to: number }[] = [];
      for (let at = 0; at < a.length && spans.length < 2;) {
        const from = at + Math.floor(next() * (a.length - at));
        const to = from + 1 + Math.floor(next() * Math.min(3, a.length - from));
        spans.push({ from, to });
        at = to + 1;
      }
      const change = textChange(a, b, spans);
      expect(change.apply(doc(a)).toString()).toBe(b);
      for (const hunk of hunks(change, a)) {
        expect(hunk.deleted).not.toMatch(LONE);
        expect(hunk.inserted).not.toMatch(LONE);
      }
      // A second preedit may lose to a replacement around the first the
      // characters the change deletes anyway; with one, the rule is whole.
      for (const span of spans.length === 1 ? spans : []) {
        change.iterChanges((fromA, toA, fromB, toB) => {
          const partial = fromA < toA && fromA < span.to && toA > span.from && (fromA > span.from || toA < span.to);
          // A hunk that deletes some of a preedit and inserts holds all of it,
          // give or take a pair the span's edge cut; one that only inserts
          // inside it deletes nothing of it.
          if (partial && toB > fromB) {
            expect(fromA).toBeGreaterThanOrEqual(span.from - 1);
            expect(toA).toBeLessThanOrEqual(span.to + 1);
            expect(fromA <= span.from || toA >= span.to).toBe(true);
          }
        });
      }
    }
  });

  test("a 2 MiB line replaced whole around a preedit is mapped in time linear in its length", () => {
    const half = "lorem ipsum dolor sit amet ".repeat(40_000);
    const from = `${half}nih${half}`;
    expect(from.length).toBeGreaterThan(2_000_000);
    const at = half.length;
    const unique = textChange(from, `Z${from}X`, [{ from: at, to: at + 3 }]);
    expect(unique.toJSON()).toEqual([[0, "Z"], from.length, [0, "X"]]);
    const twice = textChange(from, `Z${from}nihX`, [{ from: at, to: at + 3 }]);
    expect(twice.apply(Text.of([from])).toString()).toBe(`Z${from}nihX`);
    const engine = ChangeSet.of([{ from: 0, to: from.length, insert: `Z${from}X` }], from.length);
    expect(narrowPerHunk(engine, Text.of([from]), [{ from: at, to: at + 3 }]).toJSON()).toEqual(unique.toJSON());
  });
});

describe("narrowPerHunk around live preedits", () => {
  test("a whole-line hunk keeps the preedit inside it and leaves other hunks as they were", () => {
    const old = doc("top \nanihb\nend");
    const change = ChangeSet.of([{ from: 3, to: 4 }, { from: 5, to: 11, insert: "ZanihbX\n" }], old.length);
    expect(narrowPerHunk(change, old).toJSON()).toEqual([3, [1], 1, [5, "ZanihbX"], 4]);
    const narrowed = narrowPerHunk(change, old, [{ from: 6, to: 9 }]);
    expect(narrowed.toJSON()).toEqual([3, [1], 1, [0, "Z"], 5, [0, "X"], 4]);
    expect(narrowed.apply(old).toString()).toBe("top\nZanihbX\nend");
  });

  test("a preedit that crosses a hunk's edge is searched by the part inside it", () => {
    // The hunk [0, 3) holds `ni` of the preedit `nih` at [1, 4).
    const old = doc("anihb");
    const change = ChangeSet.of([{ from: 0, to: 3, insert: "ZaniX" }], old.length);
    const narrowed = narrowPerHunk(change, old, [{ from: 1, to: 4 }]);
    expect(narrowed.toJSON()).toEqual([[0, "Z"], 3, [0, "X"], 2]);
    expect(narrowed.apply(old).toString()).toBe("ZaniXhb");
  });

  describe("a split composition, `n` at [1, 2) and `ih` at [3, 5) in `anXihb`, and a change of two hunks", () => {
    // `an` to `nP` and `ih` deleted: each hunk sees one piece.
    const TWO = (): ChangeSet => ChangeSet.of([{ from: 0, to: 2, insert: "nP" }, { from: 3, to: 5 }], 6);

    test("a composition both hunks touch is placed in neither: the piece a hunk replaces is replaced whole, and a cancel leaves exactly the new text", () => {
      const spans = tagged("c", [1, 2], [3, 5]);
      const narrowed = narrowPerHunk(TWO(), doc("anXihb"), spans);
      expect(narrowed.toJSON()).toEqual([[2, "nP"], 1, [2], 1]);
      expect(narrowed.apply(doc("anXihb")).toString()).toBe("nPXb");
      expect(cancelled("anXihb", narrowed, spans)).toBe("nPXb");
    });

    // A guard: spans that name no composition are each placed by the hunk
    // that holds them.
    test("naming no composition, the piece the first hunk holds once is kept there", () => {
      const spans = [{ from: 1, to: 2 }, { from: 3, to: 5 }];
      const narrowed = narrowPerHunk(TWO(), doc("anXihb"), spans);
      expect(narrowed.toJSON()).toEqual([[1], 1, [0, "P"], 1, [2], 1]);
      expect(cancelled("anXihb", narrowed, spans)).toBe("PXb");
    });

    test("a span joined from overlapping spans of two compositions, one of them touched by both hunks, is not placed", () => {
      // `an` of one composition holds `n` of the split one.
      const spans = [...tagged("c2", [0, 2]), ...tagged("c1", [1, 2], [3, 5])];
      const change = ChangeSet.of([{ from: 0, to: 2, insert: "xanQ" }, { from: 3, to: 5 }], 6);
      const narrowed = narrowPerHunk(change, doc("anXihb"), spans);
      expect(narrowed.toJSON()).toEqual([[2, "xanQ"], 1, [2], 1]);
      expect(narrowed.apply(doc("anXihb")).toString()).toBe("xanQXb");
    });
  });

  test("a composition one hunk touches is placed while another hunk touches a different composition", () => {
    // `ni` at [1, 3) and `ka` at [6, 8) in `anib xkay`, each in a hunk of
    // its own.
    const spans = [...tagged("c1", [1, 3]), ...tagged("c2", [6, 8])];
    const change = ChangeSet.of([{ from: 0, to: 3, insert: "niZ" }, { from: 5, to: 8, insert: "kaW" }], 9);
    const narrowed = narrowPerHunk(change, doc("anib xkay"), spans);
    expect(narrowed.toJSON()).toEqual([[1], 2, [0, "Z"], 2, [1], 2, [0, "W"], 1]);
    expect(narrowed.apply(doc("anib xkay")).toString()).toBe("niZb kaWy");
    expect(cancelled("anib xkay", narrowed, spans)).toBe("Zb Wy");
  });
});

describe("a split composition beside text a change only inserts or deletes", () => {
  // `ni` at [1, 3) and `ka` at [6, 8) of one composition in `anib\nxkay`.
  const SPLIT = tagged("c", [1, 3], [6, 8]);

  test.each([
    ["inserts inside `ni`", "anYib\nZnikaW", [2, [0, "Y"], 3, [1, "Zni"], 2, [1, "W"]], "aYb\nZniW"],
    ["inserts inside `ni` and drops the second line's `ni`", "anYib\nZkaW", [2, [0, "Y"], 3, [1, "Z"], 2, [1, "W"]], "aYb\nZW"],
    ["inserts after `ni`", "anibY\nZnikaW", [4, [0, "Y"], 1, [1, "Zni"], 2, [1, "W"]], "abY\nZniW"],
  ])("a first line whose change only %s leaves each piece of `ni` where it stands, and `ka` is kept with it", (_how, to, json, left) => {
    const change = textChange("anib\nxkay", to, SPLIT);
    expect(change.toJSON()).toEqual(json);
    expect(change.apply(doc("anib\nxkay")).toString()).toBe(to);
    expect(cancelled("anib\nxkay", change, SPLIT)).toBe(left);
  });

  test("a piece the change only deletes from is not searched for elsewhere, so the composition is not placed", () => {
    const change = textChange("anib\nxkay", "anb\nZnikaW", SPLIT);
    expect(change.toJSON()).toEqual([2, [1], 2, [4, "ZnikaW"]]);
    expect(cancelled("anib\nxkay", change, SPLIT)).toBe("ab\nZnikaW");
  });

  // `Y` inserted inside `nih`, then `hb` to `Qh`.
  const TWO = (): ChangeSet => ChangeSet.of([{ from: 2, insert: "Y" }, { from: 3, to: 5, insert: "Qh" }], 5);

  test("a hunk that only inserts inside a composition does not count as a second hunk touching it", () => {
    const spans = tagged("c", [1, 4]);
    const narrowed = narrowPerHunk(TWO(), doc("anihb"), spans);
    expect(narrowed.toJSON()).toEqual([2, [0, "Y"], 1, [0, "Q"], 1, [1]]);
    expect(narrowed.apply(doc("anihb")).toString()).toBe("anYiQh");
    expect(cancelled("anihb", narrowed, spans)).toBe("aYQ");
  });

  // A guard: an untagged preedit was never counted across hunks.
  test("naming no composition, the same change keeps `h` as well", () => {
    expect(narrowPerHunk(TWO(), doc("anihb"), [{ from: 1, to: 4 }]).toJSON()).toEqual([2, [0, "Y"], 1, [0, "Q"], 1, [1]]);
  });
});

describe("a searched piece of a split composition and text the change keeps from elsewhere", () => {
  // `ni` at [1, 3) and `ka` at [6, 8) of one composition in
  // `anib\nxkayka`; the second line's change keeps `yka` from [8, 11).
  const FROM = "anib\nxkayka";
  const SPLIT = tagged("c", [1, 3], [6, 8]);

  test("a piece found only in kept text has no place, and the hunk around it replaces it", () => {
    const change = textChange(FROM, "anYib\nZyka", SPLIT);
    expect(change.toJSON()).toEqual([2, [0, "Y"], 3, [3, "Z"], 3]);
    expect(change.apply(doc(FROM)).toString()).toBe("anYib\nZyka");
    expect(cancelled(FROM, change, SPLIT)).toBe("aYb\nZyka");
  });

  test("kept text that is another composition's is not taken either", () => {
    const other = tagged("c2", [9, 11]);
    const change = textChange(FROM, "anYib\nZyka", [...SPLIT, ...other]);
    expect(change.toJSON()).toEqual([2, [0, "Y"], 3, [3, "Z"], 3]);
    expect(cancelled(FROM, change, SPLIT)).toBe("aYb\nZyka");
    expect(cancelled(FROM, change, other)).toBe("anYib\nZy");
  });

  test("a piece found once in inserted text is kept there, though kept text holds it too", () => {
    const change = textChange(FROM, "anYib\nZkaWyka", SPLIT);
    expect(change.toJSON()).toEqual([2, [0, "Y"], 3, [1, "Z"], 2, [0, "W"], 3]);
    expect(change.apply(doc(FROM)).toString()).toBe("anYib\nZkaWyka");
    expect(cancelled(FROM, change, SPLIT)).toBe("aYb\nZWyka");
  });

  test("a piece found once in inserted text after kept text that holds it is kept there", () => {
    // `ni` at [1, 3) and `ka` at [8, 10) in `anib\nkaxkay`; the second
    // line's change keeps the peer's `ka` at its start.
    const from = "anib\nkaxkay";
    const spans = tagged("c", [1, 3], [8, 10]);
    const change = textChange(from, "anYib\nkaZkaWy", spans);
    expect(change.toJSON()).toEqual([2, [0, "Y"], 5, [1, "Z"], 2, [0, "W"], 1]);
    expect(change.apply(doc(from)).toString()).toBe("anYib\nkaZkaWy");
    expect(cancelled(from, change, spans)).toBe("aYb\nkaZWy");
  });
});

describe("two compositions one change meets, one kept and one with no place", () => {
  // `k` at [0, 1) and `a` at [2, 3) of two compositions in `knaa`. The
  // change without preedits replaces `kna` with `akn` and keeps the last
  // `a`. `k` is found once, in the text that change inserts, and kept
  // there; `a` is found after it only on that kept `a`, so it has no place.
  // The text after the kept `k`, `naa` to `na`, changed alone would keep
  // `a` on the last `a`, and a cancel of it would delete that one.
  const FROM = "knaa";
  const FIRST = tagged("c0", [0, 1]);
  const SECOND = tagged("c1", [2, 3]);

  test("a composition that cannot be placed is replaced where the whole change meets it, even where the text between kept pieces alone would keep it", () => {
    expect(textChange(FROM, "akna").toJSON()).toEqual([[3, "akn"], 1]);
    const change = textChange(FROM, "akna", [...FIRST, ...SECOND]);
    expect(change.toJSON()).toEqual([[0, "a"], 2, [2, "a"]]);
    expect(change.apply(doc(FROM)).toString()).toBe("akna");
    expect(cancelled(FROM, change, SECOND)).toBe("akna");
    expect(cancelled(FROM, change, FIRST)).toBe("ana");
  });
});

describe("a composition the change leaves whole beside one it replaces", () => {
  // `a` at [1, 2) and `k` at [2, 3) of two compositions in `\nak`. The
  // change without preedits inserts `ak` in the first line, keeps the
  // second line's `a` and replaces its `k` with `Z`. The `k` that change
  // inserts lies before the kept `a`, so `k` has no place after it and the
  // second line replaces it. Placed there, the text before it, `\na` to
  // `a`, changed alone would keep `a` on the `a` the first line inserts.
  const FROM = "\nak";
  const LEFT = tagged("c1", [1, 2]);
  const HIT = tagged("c0", [2, 3]);

  test("a span the whole change leaves whole stays where that change puts it, and no composition is placed across it", () => {
    expect(textChange(FROM, "ak\naZ").toJSON()).toEqual([[0, "ak"], 2, [1, "Z"]]);
    const change = textChange(FROM, "ak\naZ", [...LEFT, ...HIT]);
    expect(change.toJSON()).toEqual([[0, "ak"], 2, [1, "Z"]]);
    expect(change.apply(doc(FROM)).toString()).toBe("ak\naZ");
    expect(cancelled(FROM, change, LEFT)).toBe("ak\nZ");
    expect(cancelled(FROM, change, HIT)).toBe("ak\naZ");
  });
});

describe("a composition the whole change deletes from beside one it places", () => {
  test("a piece the whole change deletes is deleted, not kept by the text between kept pieces on a character that change keeps", () => {
    // `\n` at [1, 2) and `k` at [3, 4) of one composition in `a\n\nkn`,
    // and `n` at [4, 5) of another. The change without preedits deletes
    // `a\n`, so the first has no place, keeps the second `\n`, and replaces
    // `kn` with `na`, in which the other `n` is found once and kept. The
    // text before it, `a\n\nk` to `\n`, changed alone would keep the first
    // `\n` on the kept one.
    const from = "a\n\nkn";
    const first = tagged("c0", [1, 2], [3, 4]);
    const second = tagged("c1", [4, 5]);
    expect(textChange(from, "\nna").toJSON()).toEqual([[2], 1, [2, "na"]]);
    const change = textChange(from, "\nna", [...first, ...second]);
    expect(change.toJSON()).toEqual([[4, "", ""], 1, [0, "a"]]);
    expect(change.apply(doc(from)).toString()).toBe("\nna");
    expect(cancelled(from, change, first)).toBe("\nna");
    expect(cancelled(from, change, second)).toBe("\na");
  });

  test("a span the whole change deletes part of keeps the rest as a preedit where that change puts it", () => {
    // `ak` at [1, 3) of one composition in `xakx\nnn\n`, and the second
    // line's last `n`, at [6, 7), of another. The change without preedits
    // deletes `xa`, keeps `kx`, and replaces the second line's `nn` with
    // `kx` and inserts `n` at the end, in which the other `n` is found once
    // and kept. The `k` left of `ak` stays where that change keeps it, and
    // a cancel deletes exactly it.
    const from = "xakx\nnn\n";
    const first = tagged("c0", [1, 3]);
    const second = tagged("c1", [6, 7]);
    expect(textChange(from, "kx\nkx\nn").toJSON()).toEqual([[2], 3, [2, "kx"], 1, [0, "n"]]);
    const change = textChange(from, "kx\nkx\nn", [...first, ...second]);
    expect(change.toJSON()).toEqual([[2], 3, [1, "kx", ""], 1, [1]]);
    expect(change.apply(doc(from)).toString()).toBe("kx\nkx\nn");
    expect(cancelled(from, change, first)).toBe("x\nkx\nn");
    expect(cancelled(from, change, second)).toBe("kx\nkx\n");
  });
});

describe("one to three compositions over random texts", () => {
  // The change without preedits cuts each span at every point where it
  // only inserts and at both ends of every run it only deletes. A piece it
  // touches nowhere stays a preedit where that change puts it, and no
  // placement crosses it; a piece it only deletes is deleted. Each
  // composition that change replaces is placed or not: a placed one's
  // spans stand where the placement put them, in text that change inserts
  // or their own, and the change replaces whole every other piece it
  // touches where that change meets it, between kept pieces as elsewhere.
  // So a character that change keeps in a piece no replacement meets is
  // kept where it keeps it, and every span the change keeps stands where a
  // placement put it or where the change without preedits puts it.

  type TaggedSpan = { from: number; to: number; composition: string };

  /// Spans of `a` from one to three compositions, two spans of one
  /// composition at least one character apart; spans of two compositions
  /// may touch.
  function randomSpans(next: () => number, a: string): TaggedSpan[] {
    const count = 1 + Math.floor(next() * 3);
    const spans: TaggedSpan[] = [];
    for (let at = Math.floor(next() * 2); at < a.length && spans.length < 4;) {
      const to = Math.min(a.length, at + 1 + Math.floor(next() * 2));
      const composition = `c${Math.floor(next() * count)}`;
      const last = spans[spans.length - 1];
      if (last !== undefined && last.to === at && last.composition === composition) {
        at += 1;
        continue;
      }
      spans.push({ from: at, to, composition });
      at = to + Math.floor(next() * 3);
    }
    return spans;
  }

  /// `a` with characters deleted, replaced and inserted at random.
  function edited(next: () => number, a: string, pieces: string): string {
    const piece = (): string => pieces[Math.floor(next() * pieces.length)]!;
    let out = "";
    for (const c of a) {
      if (next() < 0.2) out += piece();
      const roll = next();
      if (roll < 0.2) continue;
      out += roll < 0.35 ? piece() : c;
    }
    return next() < 0.3 ? out + piece() + piece() : out;
  }

  /// Where in the new text `change` keeps each character of the old.
  function keptAt(change: ChangeSet): Map<number, number> {
    const at = new Map<number, number>();
    change.iterGaps((posA, posB, length) => {
      for (let j = 0; j < length; j += 1) at.set(posA + j, posB + j);
    });
    return at;
  }

  /// The first span of `a` that `change` breaks, described; null when
  /// there is none. A character the change without preedits keeps, in a
  /// piece of its span that no hunk of that change replacing text meets,
  /// must be kept where that change keeps it, and a span `change` leaves
  /// whole must stand on no character that change keeps from outside it.
  function claimed(a: string, b: string, change: ChangeSet, spans: readonly TaggedSpan[]): string | null {
    const plain = textChange(a, b);
    const plainAt = keptAt(plain);
    const changeAt = keptAt(change);
    const keptFrom = new Map([...plainAt].map(([posA, posB]) => [posB, posA]));
    const hunks: Array<[number, number, number, number]> = [];
    plain.iterChanges((fromA, toA, fromB, toB) => hunks.push([fromA, toA, fromB, toB]));
    const cuts = new Set<number>();
    for (const [fromA, toA, fromB, toB] of hunks) {
      if (fromA === toA) cuts.add(fromA);
      else if (fromB === toB) for (const c of [fromA, toA]) cuts.add(c);
    }
    const breach = (what: string): string => `${JSON.stringify(a)} to ${JSON.stringify(b)} with ${JSON.stringify(spans)}: ${what}`;
    for (const s of spans) {
      for (let x = s.from; x < s.to; x += 1) {
        if (!plainAt.has(x)) continue;
        let lo = x;
        while (lo > s.from && !cuts.has(lo)) lo -= 1;
        let hi = x + 1;
        while (hi < s.to && !cuts.has(hi)) hi += 1;
        if (hunks.some(([fromA, toA, fromB, toB]) => fromA < toA && fromB < toB && fromA < hi && toA > lo)) continue;
        if (changeAt.get(x) !== plainAt.get(x)) return breach(`${x} of [${s.from}, ${s.to}) is kept at ${changeAt.get(x)}, not ${plainAt.get(x)}`);
      }
      let touched = false;
      change.iterChanges((fromA, toA) => {
        if (fromA < s.to && toA > s.from) touched = true;
      });
      if (touched) continue;
      for (let x = s.from; x < s.to; x += 1) {
        const y = keptFrom.get(change.mapPos(x, 1));
        if (y !== undefined && (y < s.from || y >= s.to)) return breach(`[${s.from}, ${s.to}) stands on ${y}`);
      }
    }
    return null;
  }

  test("the change gives the new text, keeps where the change without preedits keeps it each character of a span in a piece no replacement meets, and keeps no span on a character that change keeps from elsewhere", () => {
    const next = seeded(0x6b61);
    const PIECES = "akn\n";
    let found: string | null = null;
    for (let round = 0; round < 6000 && found === null; round += 1) {
      let a = "";
      const n = 3 + Math.floor(next() * 8);
      for (let i = 0; i < n; i += 1) a += PIECES[Math.floor(next() * PIECES.length)];
      const b = edited(next, a, PIECES);
      const spans = randomSpans(next, a);
      const change = textChange(a, b, spans);
      expect(change.apply(doc(a)).toString()).toBe(b);
      found = claimed(a, b, change, spans);
    }
    expect(found).toBeNull();
  });
});

describe("deletesOnly", () => {
  test("is true for deletions and an empty change and false once a hunk inserts", () => {
    expect(deletesOnly(ChangeSet.of([{ from: 0, to: 2 }, { from: 3, to: 4 }], 5))).toBe(true);
    expect(deletesOnly(ChangeSet.empty(5))).toBe(true);
    expect(deletesOnly(ChangeSet.of([{ from: 0, to: 2 }, { from: 3, insert: "x" }], 5))).toBe(false);
    expect(deletesOnly(ChangeSet.of([{ from: 1, to: 2, insert: "y" }], 5))).toBe(false);
  });
});
