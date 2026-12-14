// The native browser dialogs no shipped module may call: alert, confirm and
// prompt fail silently in chan's WKWebView and block the SPA elsewhere, so
// every app routes its prompts through a modal of its own. Each app's
// no_native_dialogs test scans its shipped sources with this matcher.

/// Bare or `window.`-qualified. A leading dot or word character means it is
/// somebody else's method (`modal.confirm(`, `this.alert(`), and a `get`,
/// `set`, `async` or `function` before the name declares one of that name
/// rather than calling the global.
const FORBIDDEN = /(?<![.\w])(?<!\b(?:get|set|async|function)\s+)(?:window\s*\.\s*)?(?:alert|confirm|prompt)\s*\(/g;

/// A comment is prose, and prose writes "closes the confirm (and the create
/// behind it)" freely. Scanning comments would point the guard at whatever
/// sentence somebody writes next instead of at a call. A `//` behind a colon
/// is a URL scheme, and blanking the rest of that line would hide a real call
/// sharing it.
const COMMENT = /\/\*[\s\S]*?\*\/|<!--[\s\S]*?-->|(?<!:)\/\/[^\n]*/g;

/// Replace every comment with spaces, keeping the newlines, so a reported
/// line number still counts to the line the call is on.
function withoutComments(text: string): string {
  return text.replace(COMMENT, (comment) => comment.replace(/[^\n]/g, " "));
}

/// Each native dialog call in `text`, as `rel:line`.
export function nativeDialogCalls(rel: string, text: string): string[] {
  const found: string[] = [];
  const code = withoutComments(text);
  FORBIDDEN.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = FORBIDDEN.exec(code)) !== null) {
    const line = code.slice(0, match.index).split("\n").length;
    found.push(`${rel}:${line}`);
  }
  return found;
}
