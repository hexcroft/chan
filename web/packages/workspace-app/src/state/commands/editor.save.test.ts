// @vitest-environment jsdom
//
// Save file, the editor's command that saves the active tab now. It is offered on the editor surface while the active file tab may be written, in no other case, and it binds no chord. Run, it saves the active tab and no other, and a tab in read mode or on a file that takes no writes is never written, however the command was reached.

import { afterEach, describe, expect, test, vi } from "vitest";
import { fileTab, readTab, resetLayout } from "../../__tests__/tabs";
import { api } from "../../api/client";
import { availableCommands, commandById, commandUnavailableReason, type Command, type CommandContext, type CommandSurface } from "../commands";
import { chordFor } from "../shortcuts";
import type { FileTab } from "../tabs.svelte";

import "./editor";

const ID = "app.file.save";
const A = "notes/a.md";
const B = "notes/b.md";

function on(activeSurface: CommandSurface): CommandContext {
  return {
    terminalOnly: false,
    terminalControl: false,
    caps: { workspace: true, files: true, drafts: true, terminal: true },
    activeSurface,
    activeSide: "a",
    activeTabId: null,
    activeExtensionId: null,
  };
}

function offered(activeSurface: CommandSurface = "file"): boolean {
  return availableCommands(on(activeSurface)).some((command) => command.id === ID);
}

/// The command as the registry holds it; a test that runs it fails here, by assertion, where none is registered.
function saveFile(): Command {
  const command = commandById(ID);
  expect(command, "Save file is registered").toBeDefined();
  return command!;
}

/// A tab whose text differs from what it last saved.
function dirty(id: string, path: string, over: Partial<FileTab> = {}): FileTab {
  return fileTab({ id, path, content: `mine ${id}`, saved: "saved", savedMtime: 1, savedMtimeNs: "1000000001", ...over });
}

/// Every write the files route is asked for, answered as written.
function writes() {
  return vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000002", disk_conflicted: false });
}

afterEach(() => {
  resetLayout([]);
  vi.restoreAllMocks();
});

describe("Save file", () => {
  test("is offered on the editor surface while the active file tab may be written, and names no chord", () => {
    resetLayout([dirty("a", A)]);

    expect({ offered: offered(), title: commandById(ID)?.title, chord: chordFor(ID) }).toEqual({ offered: true, title: "Save file", chord: null });
  });

  test.each([
    ["in read mode", { readMode: true }],
    ["on a file that takes no writes", { fsWritable: false }],
  ] as const)("is not offered for an active tab %s, and says why", (_name, over) => {
    resetLayout([dirty("a", A, over)]);

    expect({ offered: offered(), reason: commandUnavailableReason(saveFile(), on("file")) })
      .toEqual({ offered: false, reason: "Needs a writable file" });
  });

  test("is not offered off the editor surface, or with no file tab", () => {
    resetLayout([dirty("a", A)]);
    const onGraph = offered("graph");
    resetLayout([]);

    expect({ onGraph, noTab: offered() }).toEqual({ onGraph: false, noTab: false });
  });

  test("saves the active tab and no other", async () => {
    resetLayout([dirty("a", A), dirty("b", B)]);
    const write = writes();

    saveFile().run();
    await vi.waitFor(() => expect(readTab("a")?.saved).toBe("mine a"));

    expect({ writes: write.mock.calls.map((call) => [call[0], call[1]]), b: readTab("b")?.saved }).toEqual({ writes: [[A, "mine a"]], b: "saved" });
  });

  test.each([
    ["in read mode", { readMode: true }],
    ["on a file that takes no writes", { fsWritable: false }],
  ] as const)("run for an active tab %s writes nothing", async (_name, over) => {
    resetLayout([dirty("a", A, over)]);
    const write = writes();

    saveFile().run();
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect({ writes: write.mock.calls.length, saved: readTab("a")?.saved }).toEqual({ writes: 0, saved: "saved" });
  });
});
