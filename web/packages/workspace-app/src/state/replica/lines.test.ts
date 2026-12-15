import { describe, expect, test } from "vitest";
import { Text } from "@codemirror/state";
import { keptLines, lineChange, lineCount, metricLines } from "./lines";

function applied(from: string, to: string): string {
  return lineChange(from, to).apply(Text.of(from.split("\n"))).toString();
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
