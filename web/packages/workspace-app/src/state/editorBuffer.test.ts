// The reader of format-1 recovery entries, the ones earlier releases wrote
// under `chan:editor-buffer:` and `chan:editor-buffer-draft:`. This page
// writes none and removes none: an older page open beside it may replace an
// entry at any moment, and its own prune removes its own. Each entry here is
// written by hand, as an earlier release's page left it.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { bufferKey, consumeLegacyEntry, divergentBufferOrNull, readEditorBuffer } from "./editorBuffer";
import { LEGACY_CONSUMED_KEY } from "./recoveryCodec";
import { draftClientPath } from "../api/fileIdentity";
import { workspace } from "./workspace.svelte";
import type { WorkspaceInfo } from "../api/types";

const MS_PER_DAY = 24 * 60 * 60 * 1000;

/// An entry an earlier page load left for `key`, as it wrote them.
function writeForeignBuffer(
  key: string,
  content: string,
  path: string,
  updatedAt: number = Date.now(),
  sessionId = "previous-load",
): void {
  localStorage.setItem(bufferKey(key), JSON.stringify({ content, updatedAt, path, sessionId }));
}

/// Every key the store holds, sorted.
function storedKeys(): string[] {
  return Array.from({ length: localStorage.length }, (_, i) => localStorage.key(i)!).sort();
}

beforeEach(() => {
  localStorage.clear();
});

afterEach(() => {
  vi.restoreAllMocks();
  workspace.info = null;
});

describe("reading an entry", () => {
  test("returns what an earlier release stored, with its liveness stamp", () => {
    localStorage.setItem(
      bufferKey("notes/a.md"),
      JSON.stringify({ content: "hello", updatedAt: 7, path: "notes/a.md", sessionId: "older-load", liveness: "lock" }),
    );

    expect(readEditorBuffer("notes/a.md")).toEqual({
      content: "hello",
      updatedAt: 7,
      path: "notes/a.md",
      sessionId: "older-load",
      liveness: "lock",
    });
  });

  test("an entry with no stamp, or a stamp this reader does not know, reads with none", () => {
    localStorage.setItem(bufferKey("a.md"), JSON.stringify({ content: "x", updatedAt: 1, path: "a.md", sessionId: "s" }));
    localStorage.setItem(bufferKey("b.md"), JSON.stringify({ content: "x", updatedAt: 1, path: "b.md", sessionId: "s", liveness: "heartbeat" }));

    expect([readEditorBuffer("a.md")?.liveness, readEditorBuffer("b.md")?.liveness]).toEqual([undefined, undefined]);
  });

  test("read returns null when no entry", () => {
    expect(readEditorBuffer("notes/missing.md")).toBeNull();
  });

  test("bufferKey uses the expected namespace prefix", () => {
    expect(bufferKey("notes/a.md")).toBe("chan:editor-buffer:notes/a.md");
  });

  test("a read the store refuses reads as no entry and throws nothing", () => {
    writeForeignBuffer("notes/a.md", "kept", "notes/a.md");
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new DOMException("storage read refused", "SecurityError");
    });

    expect(readEditorBuffer("notes/a.md")).toBeNull();
  });
});

describe("workspace namespacing", () => {
  test("namespaces the key by workspace root so a same-relpath file in two workspaces does not collide", () => {
    workspace.info = { root: "/ws-a" } as unknown as WorkspaceInfo;
    const a = bufferKey("README.md");
    workspace.info = { root: "/ws-b" } as unknown as WorkspaceInfo;
    const b = bufferKey("README.md");
    expect(a).not.toBe(b);
    expect(a).toBe("chan:editor-buffer:/ws-a:README.md");
    expect(b).toBe("chan:editor-buffer:/ws-b:README.md");
  });

  test("falls back to the un-namespaced key when no workspace is mounted", () => {
    workspace.info = null;
    expect(bufferKey("README.md")).toBe("chan:editor-buffer:README.md");
  });
});

// A malformed entry may be an older page's, or one this reader cannot parse:
// it is not this page's to remove.
describe("a malformed entry", () => {
  test.each([
    ["JSON that does not parse", "not-json"],
    ["a field of the wrong type", JSON.stringify({ content: "ok", updatedAt: "not-a-number", path: "x.md", sessionId: "s" })],
    ["no sessionId", JSON.stringify({ content: "ok", updatedAt: 1, path: "x.md" })],
  ])("with %s reads as no entry and stays stored", (_what, raw) => {
    localStorage.setItem(bufferKey("bad"), raw);

    expect({ read: readEditorBuffer("bad"), offered: divergentBufferOrNull("bad", "bad", "disk"), kept: localStorage.getItem(bufferKey("bad")) })
      .toEqual({ read: null, offered: null, kept: raw });
  });
});

describe("the offer decision", () => {
  test("returns null when no buffer exists", () => {
    expect(divergentBufferOrNull("notes/a.md", "notes/a.md", "disk")).toBeNull();
  });

  test("returns null when the entry's content matches disk, and leaves the entry", () => {
    writeForeignBuffer("notes/a.md", "same", "notes/a.md");
    expect(divergentBufferOrNull("notes/a.md", "notes/a.md", "same")).toBeNull();
    expect(readEditorBuffer("notes/a.md")?.content).toBe("same");
  });

  test("returns the entry when an earlier load's content diverges", () => {
    writeForeignBuffer("notes/a.md", "recovered", "notes/a.md");
    expect(divergentBufferOrNull("notes/a.md", "notes/a.md", "disk")?.content).toBe("recovered");
  });

  test("ignores an entry stored for another path and leaves it intact", () => {
    writeForeignBuffer("notes/a.md", "from-other-file", "notes/old.md");
    expect(divergentBufferOrNull("notes/a.md", "notes/new.md", "disk")).toBeNull();
    expect(readEditorBuffer("notes/a.md")?.content).toBe("from-other-file");
  });

  // The format-1 key joins the root and the path with an unescaped colon, so
  // root `/w` with path `p:q` and root `/w:p` with path `q` share one key.
  test("the entry of root /w and path p:q is not offered to root /w:p and path q, and stays", () => {
    workspace.info = { root: "/w" } as unknown as WorkspaceInfo;
    writeForeignBuffer("p:q", "text of p:q in /w", "p:q");
    const key = bufferKey("p:q");
    workspace.info = { root: "/w:p" } as unknown as WorkspaceInfo;

    expect({ sameKey: bufferKey("q") === key, offered: divergentBufferOrNull("q", "q", "disk") }).toEqual({ sameKey: true, offered: null });
    expect(localStorage.getItem(key), "the entry is left as it is").not.toBeNull();
  });

  test("returns a diverging buffer however long ago it was stamped, and leaves it stored", () => {
    writeForeignBuffer("notes/a.md", "older work", "notes/a.md", Date.now() - 8 * MS_PER_DAY);
    expect(divergentBufferOrNull("notes/a.md", "notes/a.md", "disk")?.content).toBe("older work");
    expect(readEditorBuffer("notes/a.md")?.content).toBe("older work");
  });

  test("a draft's entry is offered against the seed, and not once the saved text holds it", () => {
    const path = ".Drafts/untitled-1.md";
    const seed = "# Draft\n";
    expect(divergentBufferOrNull(path, path, seed)).toBeNull();

    writeForeignBuffer(path, "# Draft\nrecovered work", path);
    expect(divergentBufferOrNull(path, path, seed)?.content).toBe("# Draft\nrecovered work");
    expect(divergentBufferOrNull(path, path, "# Draft\nrecovered work")).toBeNull();
  });
});

describe("a draft's entry", () => {
  const MARK = String.fromCharCode(0);
  const draft = draftClientPath({ path: "untitled/draft.md", draft_id: "v1:abc" });
  const draftKey = "chan:editor-buffer-draft:/ws:v1%3Aabc:untitled/draft.md";

  test("is read from a key of its own that holds no mark, apart from a user file at the draft's path", () => {
    workspace.info = { root: "/ws" } as unknown as WorkspaceInfo;
    writeForeignBuffer(draft, "draft text", draft);
    writeForeignBuffer("untitled/draft.md", "user text", "untitled/draft.md");

    expect(storedKeys().some((key) => key.includes(MARK)), "a key holding the mark").toBe(false);
    expect(storedKeys(), "the two keys").toEqual([draftKey, "chan:editor-buffer:/ws:untitled/draft.md"].sort());
    expect(readEditorBuffer(draft)?.content, "the draft's buffer").toBe("draft text");
    expect(readEditorBuffer("untitled/draft.md")?.content, "the user file's buffer").toBe("user text");
  });
});

// A Discard, or a Restore whose copy was proved, consumes the exact version
// offered: the page remembers it and records it in a list other pages read.
// The entry itself stays.
describe("a consumed entry", () => {
  const PATH = "notes/a.md";

  function consumedList(): unknown {
    return JSON.parse(localStorage.getItem(LEGACY_CONSUMED_KEY) ?? "null");
  }

  test("is not offered again, stays stored, and is recorded by its exact version", () => {
    writeForeignBuffer(PATH, "left behind", PATH, 41, "older-load");
    const offered = divergentBufferOrNull(PATH, PATH, "disk")!;
    consumeLegacyEntry(PATH, offered);

    expect({ again: divergentBufferOrNull(PATH, PATH, "disk"), kept: readEditorBuffer(PATH)?.content, list: consumedList() }).toEqual({
      again: null,
      kept: "left behind",
      list: [{ key: bufferKey(PATH), sessionId: "older-load", updatedAt: 41 }],
    });
  });

  test("leaves a later version of the key offered: the same writer's newer write, or another writer's", () => {
    writeForeignBuffer(PATH, "first", PATH, 1, "older-load");
    consumeLegacyEntry(PATH, divergentBufferOrNull(PATH, PATH, "disk")!);
    writeForeignBuffer(PATH, "newer of the same writer", PATH, 2, "older-load");
    const sameWriter = divergentBufferOrNull(PATH, PATH, "disk")?.content;
    writeForeignBuffer(PATH, "another writer's", PATH, 1, "another-load");

    expect({ sameWriter, another: divergentBufferOrNull(PATH, PATH, "disk")?.content }).toEqual({
      sameWriter: "newer of the same writer",
      another: "another writer's",
    });
  });

  test("by another page, read from the shared list, is not offered here", () => {
    writeForeignBuffer(PATH, "answered elsewhere", PATH, 5, "older-load");
    localStorage.setItem(LEGACY_CONSUMED_KEY, JSON.stringify([{ key: bufferKey(PATH), sessionId: "older-load", updatedAt: 5 }]));

    expect(divergentBufferOrNull(PATH, PATH, "disk")).toBeNull();
  });

  test("a list this reader cannot parse consumes nothing, and a consumption still adds to it", () => {
    writeForeignBuffer(PATH, "left behind", PATH, 3, "older-load");
    localStorage.setItem(LEGACY_CONSUMED_KEY, "not-json");
    const offered = divergentBufferOrNull(PATH, PATH, "disk");
    consumeLegacyEntry(PATH, offered!);

    expect({ offered: offered?.content, list: consumedList() }).toEqual({
      offered: "left behind",
      list: [{ key: bufferKey(PATH), sessionId: "older-load", updatedAt: 3 }],
    });
  });

  test("a consumption whose list write throws at quota is not re-offered on this page, and is re-offered after a reload", async () => {
    writeForeignBuffer(PATH, "left behind", PATH, 9, "older-load");
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key === LEGACY_CONSUMED_KEY) throw new DOMException("full", "QuotaExceededError");
      return setItem.call(this, key, value);
    });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    let thrown: unknown = null;
    try {
      consumeLegacyEntry(PATH, divergentBufferOrNull(PATH, PATH, "disk")!);
    } catch (error) {
      thrown = error;
    }
    const onThisPage = divergentBufferOrNull(PATH, PATH, "disk");

    // A reload is a new instance of the module, with no memory of this one.
    vi.resetModules();
    const reloaded = await import("./editorBuffer");

    expect({ thrown, onThisPage, list: localStorage.getItem(LEGACY_CONSUMED_KEY) }).toEqual({ thrown: null, onThisPage: null, list: null });
    expect(reloaded.divergentBufferOrNull(PATH, PATH, "disk")?.content, "offered again after the reload").toBe("left behind");
  });
});
