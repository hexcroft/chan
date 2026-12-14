// The native browser dialogs no shipped module may call: alert, confirm and
// prompt fail silently in chan's WKWebView and block the SPA elsewhere, so
// every app routes its prompts through a modal of its own. Each app's
// no_native_dialogs test scans its shipped sources with this matcher.
//
// It reads text, not a syntax tree. Shapes it is known to misread: a regex
// literal after `)`, `]`, `}`, `<`, a `>` that is not an arrow's `=>`, or a
// name other than a keyword is read as division, so a `/*`, `//`, quote or
// backtick in it is taken for what it would be in code; a quote in a
// component's markup opens a string that ends at its line. A comment
// opener with no closer blanks nothing.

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
      // An opener with no closer is not a comment: blanking to the end of
      // the file would hide every call after it.
      const close = text.indexOf("*/", i + 2);
      if (close < 0) {
        i += 2;
      } else {
        blank(i, close + 2);
        i = close + 2;
      }
    } else if (c === "/" && text[i + 1] === "/" && text[i - 1] !== ":") {
      const newline = text.indexOf("\n", i);
      const stop = newline < 0 ? end : newline;
      blank(i, stop);
      i = stop;
    } else if (c === "<" && text.startsWith("<!--", i)) {
      const close = text.indexOf("-->", i + 4);
      if (close < 0) {
        i += 4;
      } else {
        blank(i, close + 3);
        i = close + 3;
      }
    } else if (c === "/" && regexMayStart(out, i)) {
      // A regex literal is passed over whole: `/[/*?]/` holds no comment.
      i = regexEnd(text, i) ?? i + 1;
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

/// The keywords after which a `/` opens a regex literal, not a division.
const REGEX_AFTER_WORD = new Set([
  "return", "typeof", "case", "in", "of", "delete", "void", "throw", "new",
  "instanceof", "yield", "await", "else", "do",
]);

/// Whether the `/` at `at` can open a regex literal, judged by the code
/// before it (`out`, with the comments so far already blank): the start of
/// the text, an operator, an arrow's `=>`, an opening bracket, a comma or a
/// keyword. After a name, a number, `)` or `]` it divides; `<`, a lone `>`
/// and `}` are left out so a component's markup (`</p>`, `{a}/{b}`) is not
/// read as one.
function regexMayStart(out: string[], at: number): boolean {
  let k = at - 1;
  while (k >= 0 && /\s/.test(out[k])) k--;
  if (k < 0) return true;
  if (out[k] === ">" && k > 0 && out[k - 1] === "=") return true;
  if ("(,=:[!&|?{;+-*%~^".includes(out[k])) return true;
  if (!/[\w$]/.test(out[k])) return false;
  let start = k;
  while (start > 0 && /[\w$]/.test(out[start - 1])) start--;
  return REGEX_AFTER_WORD.has(out.slice(start, k + 1).join(""));
}

/// Past the regex literal opening at `start`, or null when no closing `/`
/// comes before the end of the line. A `/` inside a character class does
/// not close it.
function regexEnd(text: string, start: number): number | null {
  let inClass = false;
  let k = start + 1;
  while (k < text.length) {
    const c = text[k];
    if (c === "\\") {
      k += 2;
      continue;
    }
    if (c === "\n") return null;
    if (c === "/" && !inClass) return k + 1;
    if (c === "[") inClass = true;
    else if (c === "]") inClass = false;
    k++;
  }
  return null;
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
