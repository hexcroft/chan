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
});
