// @vitest-environment jsdom
//
// The trailing-whitespace strip: one matcher gives the ranges a strip
// deletes, and the text strip, the change a save applies and the editor's
// own strip all delete exactly those.

import { EditorState, Text } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, describe, expect, test } from "vitest";

import { removeTrailingWhitespace, stripTrailingWhitespaceText, trailingWhitespaceChange, trailingWhitespaceRanges } from "./tools";

const views: EditorView[] = [];

afterEach(() => {
  for (const view of views.splice(0)) view.destroy();
});

/// Each case: a text, the runs a strip deletes, and the stripped text.
const cases: Array<[string, string, Array<{ from: number; to: number }>, string]> = [
  ["no whitespace", "a\nb", [], "a\nb"],
  ["spaces and tabs at line ends", "a  \n\tb\t", [{ from: 1, to: 3 }, { from: 6, to: 7 }], "a\n\tb"],
  ["a line of whitespace alone", "a\n \t\nb", [{ from: 2, to: 4 }], "a\n\nb"],
  ["a CRLF line end", "a \r\nb\t", [{ from: 1, to: 2 }, { from: 5, to: 6 }], "a\r\nb"],
  ["a lone CR line end", "a \rb", [{ from: 1, to: 2 }], "a\rb"],
  ["a line separator", "a \u2028b ", [{ from: 1, to: 2 }, { from: 4, to: 5 }], "a\u2028b"],
  ["a paragraph separator", "a\t\u2029b", [{ from: 1, to: 2 }], "a\u2029b"],
  ["whitespace inside a line", "a  b \n", [{ from: 4, to: 5 }], "a  b\n"],
];

describe("the trailing-whitespace strip", () => {
  test.each(cases)("of a text with %s deletes exactly the runs that end a line", (_what, text, ranges, stripped) => {
    expect(trailingWhitespaceRanges(text)).toEqual(ranges);
    expect(stripTrailingWhitespaceText(text)).toBe(stripped);
  });

  test.each(cases)("as one change, over a text with %s, only deletes and gives the stripped text", (_what, text, ranges, stripped) => {
    const change = trailingWhitespaceChange(text);
    const deleted: Array<{ from: number; to: number }> = [];
    let inserted = "";
    change.iterChanges((fromA, toA, _fromB, _toB, ins) => {
      deleted.push({ from: fromA, to: toA });
      inserted += ins.toString();
    });
    expect({ length: change.length, deleted, inserted, text: change.apply(Text.of(text.split("\n"))).toString() })
      .toEqual({ length: text.length, deleted: ranges, inserted: "", text: stripped });
  });

  // An editor's document holds no carriage return, so the cases with one
  // are left to the text strip.
  test.each(cases.filter(([, text]) => !text.includes("\r")))("in an editor over a text with %s, leaves the text the text strip gives", (_what, text, ranges, stripped) => {
    const view = new EditorView({ state: EditorState.create({ doc: text }) });
    views.push(view);
    expect({ changed: removeTrailingWhitespace(view), text: view.state.doc.toString() }).toEqual({ changed: ranges.length > 0, text: stripped });
  });
});
