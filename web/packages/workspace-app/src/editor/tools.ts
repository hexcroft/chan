import { syntaxTree } from "@codemirror/language";
import {
  Decoration,
  EditorView,
  ViewPlugin,
  type DecorationSet,
  type ViewUpdate,
} from "@codemirror/view";
import {
  foldEffect,
  foldedRanges,
  unfoldEffect,
} from "@codemirror/language";
import { ChangeSet, RangeSetBuilder, type Extension } from "@codemirror/state";

const trailingWhitespaceMark = Decoration.mark({
  class: "cm-trailing-whitespace",
});

// Keep these tools CM-native so stripping/folding maps selections and
// history like ordinary editor edits instead of rewriting the Svelte buffer.
function buildTrailingWhitespaceDecorations(view: EditorView): DecorationSet {
  const builder = new RangeSetBuilder<Decoration>();
  const lineCount = view.state.doc.lines;
  for (let n = 1; n <= lineCount; n++) {
    const line = view.state.doc.line(n);
    const match = /[ \t]+$/.exec(line.text);
    if (!match) continue;
    builder.add(line.from + match.index, line.to, trailingWhitespaceMark);
  }
  return builder.finish();
}

export function trailingWhitespaceHighlight(): Extension {
  const plugin = ViewPlugin.fromClass(
    class {
      decorations: DecorationSet;

      constructor(view: EditorView) {
        this.decorations = buildTrailingWhitespaceDecorations(view);
      }

      update(update: ViewUpdate): void {
        if (update.docChanged || update.viewportChanged) {
          this.decorations = buildTrailingWhitespaceDecorations(update.view);
        }
      }
    },
    {
      decorations: (plugin) => plugin.decorations,
    },
  );
  return [plugin] as Extension;
}

/// The runs of spaces and tabs that end a line of `text`, in order: what a
/// strip deletes, and all it deletes. A line ends where a multiline end
/// anchor matches, before "\n", "\r", U+2028 or U+2029, so a line that a
/// separator splits loses the run before the separator too. The whitespace
/// command, the save and `removeTrailingWhitespace` all strip by these
/// ranges.
export function trailingWhitespaceRanges(text: string): Array<{ from: number; to: number }> {
  const ranges: Array<{ from: number; to: number }> = [];
  const run = /[ \t]+$/gm;
  for (let m = run.exec(text); m !== null; m = run.exec(text)) {
    ranges.push({ from: m.index, to: m.index + m[0].length });
  }
  return ranges;
}

export function stripTrailingWhitespaceText(text: string): string {
  let out = "";
  let at = 0;
  for (const { from, to } of trailingWhitespaceRanges(text)) {
    out += text.slice(at, from);
    at = to;
  }
  return out + text.slice(at);
}

/// The strip of `text` as one change over it that only deletes.
export function trailingWhitespaceChange(text: string): ChangeSet {
  return ChangeSet.of(trailingWhitespaceRanges(text), text.length);
}

export function removeTrailingWhitespace(view: EditorView): boolean {
  const changes = trailingWhitespaceRanges(view.state.doc.toString());
  if (changes.length === 0) return false;
  view.dispatch({ changes });
  return true;
}

function fencedCodeRanges(view: EditorView): Array<{ from: number; to: number }> {
  const ranges: Array<{ from: number; to: number }> = [];
  syntaxTree(view.state).iterate({
    enter(node) {
      if (node.name !== "FencedCode" && node.name !== "CodeBlock") return;
      const fromLine = view.state.doc.lineAt(node.from);
      const toLine = view.state.doc.lineAt(node.to);
      if (fromLine.number === toLine.number) return;
      const from = fromLine.to;
      const to = toLine.from > from ? toLine.from - 1 : node.to;
      if (to > from) ranges.push({ from, to });
    },
  });
  return ranges;
}

function foldedRangeAt(view: EditorView, from: number): { from: number; to: number } | null {
  let hit: { from: number; to: number } | null = null;
  foldedRanges(view.state).between(from, from, (foldFrom, foldTo) => {
    hit = { from: foldFrom, to: foldTo };
    return false;
  });
  return hit;
}

export function toggleCodeBlocks(view: EditorView): boolean {
  const ranges = fencedCodeRanges(view);
  if (ranges.length === 0) return false;
  const hasOpenBlock = ranges.some((range) => !foldedRangeAt(view, range.from));
  if (hasOpenBlock) {
    view.dispatch({ effects: ranges.map((range) => foldEffect.of(range)) });
  } else {
    const folded = ranges
      .map((range) => foldedRangeAt(view, range.from))
      .filter((range): range is { from: number; to: number } => Boolean(range));
    if (folded.length === 0) return false;
    view.dispatch({ effects: folded.map((range) => unfoldEffect.of(range)) });
  }
  return true;
}
