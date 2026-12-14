// @vitest-environment node

import { describe, expect, test } from "vitest";
import { nativeDialogCalls } from "./nativeDialogs";

describe("the native dialog matcher", () => {
  test("names a call, however it is spelled", () => {
    for (const source of [
      `confirm("really?");`,
      `window.confirm("really?");`,
      `window . prompt("name");`,
      `if (alert ("gone")) return;`,
    ]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual(["./x.ts:1"]);
    }
  });

  test("ignores a call somebody else owns", () => {
    for (const source of [
      `modal.confirm("really?");`,
      `this.alert("gone");`,
      `let confirmRevoke = $state(null);`,
    ]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual([]);
    }
  });

  test("ignores a declaration of that name", () => {
    for (const source of [
      `const command = { get confirm() { return null; } };`,
      `class Gate { set prompt(value) {} }`,
      `async function alert(message) {}`,
    ]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual([]);
    }
  });

  test("ignores prose in all three comment forms", () => {
    for (const source of [
      `// Escape closes the confirm (the create modal is behind it).`,
      `/* the prompt (Hide / Close / Cancel) */`,
      `<!-- the alert (a banner, not a dialog) -->`,
    ]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual([]);
    }
  });

  test("still reads the call on a line that carries a URL", () => {
    const source = `const docs = "https://chan.app/tokens"; confirm("really?");`;
    expect(nativeDialogCalls("./x.ts", source)).toEqual(["./x.ts:1"]);
  });

  test("counts lines past a blanked comment", () => {
    const source = `// the confirm (a sentence about one)\nconfirm("really?");\n`;
    expect(nativeDialogCalls("./x.ts", source)).toEqual(["./x.ts:2"]);
  });

  test("names a call qualified by any name of the global object", () => {
    for (const source of [`globalThis.alert("gone");`, `self.prompt("name");`]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual(["./x.ts:1"]);
    }
    expect(nativeDialogCalls("./x.ts", `modal.self.confirm("really?");`)).toEqual([]);
  });

  test("reads a call on the line after a property named like a declaration keyword", () => {
    // Without a semicolon the first line ends at the newline: `.get` and
    // `.set` read a property, and the next line calls the dialog.
    const qualified = `const read = new Map().get\nwindow.confirm("continue?");\n`;
    const bare = `const write = new Map().set\nalert("hello");\n`;
    expect(nativeDialogCalls("./x.ts", qualified)).toEqual(["./x.ts:2"]);
    expect(nativeDialogCalls("./x.ts", bare)).toEqual(["./x.ts:2"]);
  });

  test("takes a declaration keyword only on the name's own line, and never for a qualified name", () => {
    for (const [source, found] of [
      [`class Gate {\n  get   confirm() { return null; }\n}`, []],
      [`class Gate {\n  get\n  confirm() { return null; }\n}`, ["./x.ts:3"]],
      [`const pick = map.get confirm("x");`, ["./x.ts:1"]],
      [`set window.confirm("x");`, ["./x.ts:1"]],
      [`async globalThis.alert("x");`, ["./x.ts:1"]],
    ] as const) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual(found);
    }
  });

  test("reads comment markers inside a string as text", () => {
    const source = `const a = 1;\nif ("//host".startsWith("//")) window.alert("hello");\n`;
    expect(nativeDialogCalls("./x.ts", source)).toEqual(["./x.ts:2"]);
    for (const quoted of [
      `'//'; confirm("x");`,
      `"/* not a comment"; prompt("x");`,
      "`<!-- a ${`//`} b`; alert(\"x\");",
      `const re = /\\/*$/; confirm("x");`,
    ]) {
      expect(nativeDialogCalls("./x.ts", quoted), quoted).toEqual(["./x.ts:1"]);
    }
  });

  test("still blanks a comment after a string closes, and inside a template's expression", () => {
    for (const source of [
      `const s = "a"; // the confirm (prose)`,
      "const t = `${x /* the alert (prose) */}`;",
      `const s = 'it\\'s'; /* the prompt (prose) */`,
    ]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual([]);
    }
  });

  test("reads a call past a regex literal holding comment markers", () => {
    const check = `const invalidName = /[/*?]/;\nif (invalidName.test("a/b")) window.alert("Invalid name");\n`;
    expect(nativeDialogCalls("./x.ts", check)).toEqual(["./x.ts:2"]);
    const thenComment = `${check}/* a real block comment: the confirm (prose) */\nconst done = true;\n`;
    expect(nativeDialogCalls("./x.ts", thenComment)).toEqual(["./x.ts:2"]);
    for (const source of [
      "const tick = /[`]/;\n// the confirm (prose)\n",
      `function f() { return /"\\/\\//.test(x); } // the alert (prose)`,
    ]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual([]);
    }
  });

  test("reads a call past a regex literal an arrow function returns", () => {
    const source = [
      `const invalidName = (name: string) => /[/*?]/.test(name);`,
      `if (invalidName("a/b")) window.alert("Invalid name");`,
      `/* a real later comment */`,
    ].join("\n");
    expect(nativeDialogCalls("./x.ts", source)).toEqual(["./x.ts:2"]);
    // A `>` closing markup is no arrow: the slashes in this prose divide,
    // and the comment between them is still blanked.
    expect(nativeDialogCalls("./x.svelte", `<p>/a <!-- the confirm (prose) --> b/</p>`)).toEqual([]);
  });

  test("still reads division as division", () => {
    for (const source of [
      `const half = total / 2; // the confirm (prose)`,
      `const r = a / b / c; /* the alert (prose) */`,
    ]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual([]);
    }
  });

  test("blanks nothing after a comment opener with no closer", () => {
    for (const source of [`const a = 1; /* never closed\nalert("x");\n`, `<!-- never closed\nalert("x");\n`]) {
      expect(nativeDialogCalls("./x.ts", source), source).toEqual(["./x.ts:2"]);
    }
  });

  test("reports each call's line through strings, templates and comments", () => {
    const source = [
      `const url = "https://chan.app"; // confirm (prose)`,
      "const t = `line one",
      "line two ${\"//\"} still the template",
      "`; alert(\"a\");",
      `/* a`,
      `   prompt (prose) */ window.confirm("b");`,
    ].join("\n");
    expect(nativeDialogCalls("./x.ts", source)).toEqual(["./x.ts:4", "./x.ts:6"]);
  });
});
