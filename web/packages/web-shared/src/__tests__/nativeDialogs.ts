// The native browser dialogs no shipped module may call: alert, confirm and
// prompt fail silently in chan's WKWebView and block the SPA elsewhere, so
// every app routes its prompts through a modal of its own. Each app's
// no_native_dialogs test scans its shipped sources with this matcher.
//
// It reads text, not a syntax tree. Shapes it is known to misread: a regex
// literal holding an unescaped `/*` or `//` (`/[/*]/`) starts a comment, and
// one holding a quote or a backtick starts a string, as an unmatched quote in
// a component's markup does; a string ends at its line.

/// Bare, or qualified by the global object (`window.`, `globalThis.`,
/// `self.`). A leading dot or word character means it is somebody else's
/// method (`modal.confirm(`, `this.alert(`). The qualifier is captured: a
/// qualified name is always the global's.
const CALL = /(?<![.\w])((?:window|globalThis|self)\s*\.\s*)?(?:alert|confirm|prompt)\s*\(/g;

/// What stands before a bare name, on its own line, when the name is
/// declared rather than called: `get confirm()`, `set prompt(v)`, `async
/// alert()`, `function alert()`. A keyword read as a property (`map.get`) or
/// on an earlier line declares nothing.
const DECLARED = /(?<![.\w])(?:get|set|async|function)[ \t]+$/;

/// Replace every comment with spaces, keeping the newlines, so a reported
/// line number still counts to the line the call is on. A comment is prose,
/// and prose writes "closes the confirm (and the create behind it)" freely.
///
/// One pass over the text: `//`, `/* */` and `<!-- -->` are comments only
/// where code is, never inside a quoted string or a template literal, whose
/// `${}` expressions are code again. A `//` behind a colon is a URL scheme
/// in a component's markup, and blanking the rest of that line would hide a
/// real call sharing it.
function withoutComments(text: string): string {
  const out = text.split("");
  const end = text.length;
  const blank = (from: number, to: number) => {
    for (let k = from; k < to; k++) if (out[k] !== "\n") out[k] = " ";
  };
  // The brace depth inside each open `${}` expression, innermost last.
  const expressions: number[] = [];
  let inTemplate = false;
  let i = 0;
  while (i < end) {
    const c = text[i];
    if (inTemplate) {
      if (c === "\\") {
        i += 2;
      } else if (c === "`") {
        inTemplate = false;
        i++;
      } else if (c === "$" && text[i + 1] === "{") {
        expressions.push(0);
        inTemplate = false;
        i += 2;
      } else {
        i++;
      }
      continue;
    }
    if (c === "\\") {
      // Only a regex literal escapes in code: `\/` is not a comment.
      i += 2;
    } else if (c === "/" && text[i + 1] === "*") {
      const close = text.indexOf("*/", i + 2);
      const stop = close < 0 ? end : close + 2;
      blank(i, stop);
      i = stop;
    } else if (c === "/" && text[i + 1] === "/" && text[i - 1] !== ":") {
      const newline = text.indexOf("\n", i);
      const stop = newline < 0 ? end : newline;
      blank(i, stop);
      i = stop;
    } else if (c === "<" && text.startsWith("<!--", i)) {
      const close = text.indexOf("-->", i + 4);
      const stop = close < 0 ? end : close + 3;
      blank(i, stop);
      i = stop;
    } else if (c === '"' || c === "'") {
      i = quotedEnd(text, i);
    } else if (c === "`") {
      inTemplate = true;
      i++;
    } else if (c === "{" && expressions.length > 0) {
      expressions[expressions.length - 1]++;
      i++;
    } else if (c === "}" && expressions.length > 0) {
      if (expressions[expressions.length - 1] === 0) {
        expressions.pop();
        inTemplate = true;
      } else {
        expressions[expressions.length - 1]--;
      }
      i++;
    } else {
      i++;
    }
  }
  return out.join("");
}

/// Where the quoted string opening at `start` ends: past its closing quote,
/// or at the end of its line when it has none, as a quote in prose does.
function quotedEnd(text: string, start: number): number {
  const quote = text[start];
  let k = start + 1;
  while (k < text.length) {
    const c = text[k];
    if (c === "\\") k += 2;
    else if (c === quote) return k + 1;
    else if (c === "\n") return k;
    else k++;
  }
  return text.length;
}

/// Each native dialog call in `text`, as `rel:line`.
export function nativeDialogCalls(rel: string, text: string): string[] {
  const found: string[] = [];
  const code = withoutComments(text);
  CALL.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = CALL.exec(code)) !== null) {
    const lineStart = code.lastIndexOf("\n", match.index - 1) + 1;
    if (!match[1] && DECLARED.test(code.slice(lineStart, match.index))) continue;
    const line = code.slice(0, match.index).split("\n").length;
    found.push(`${rel}:${line}`);
  }
  return found;
}
