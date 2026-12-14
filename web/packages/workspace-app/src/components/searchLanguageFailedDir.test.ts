// @vitest-environment jsdom
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import SearchPanel from "./SearchPanel.svelte";
import { searchPanel, tree } from "../state/store.svelte";

import { api } from "../api/client";

vi.mock("../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/client")>();
  return {
    ...actual,
    api: {
      ...actual.api,
      list: vi.fn(async () => []),
      searchContent: vi.fn(async () => ({ hits: [], readiness: null })),
      reportFile: vi.fn(),
      searchLanguage: vi.fn(async () => ({
        rows: [{ path: "ok/main.rs", code: 37, language: "Rust" }], more: false,
      })),
    },
  };
});

import { installEditorDom } from "../__tests__/wysiwyg";

installEditorDom();

/// The panel searches from its input's oninput, not from an effect on
/// searchPanel.query, so a programmatic assignment schedules nothing.
function typeQuery(target: HTMLElement, text: string): void {
  const input = target.querySelector("input")!;
  input.value = text;
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

const mounted: Array<Record<string, unknown>> = [];

/// The query is debounced by 200ms before the request starts, so a settle made
/// only of microtask turns never reaches it.
async function settle(turns = 14): Promise<void> {
  await tick();
  await new Promise((r) => setTimeout(r, 260));
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await Promise.resolve();
    await new Promise((r) => setTimeout(r, 0));
  }
}

beforeEach(() => {
  searchPanel.inspectorOpen = false;
  tree.entries = [
    { path: "locked", is_dir: true, size: 0, mtime: null },
    { path: "ok", is_dir: true, size: 0, mtime: null },
  ];
  tree.loadedDirs = {};
  tree.loadingDirs = {};
  tree.dirErrors = {};
  searchPanel.open = true;
  searchPanel.query = "";
});

afterEach(() => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  searchPanel.open = false;
  searchPanel.query = "";
  tree.entries = [];
  tree.loadedDirs = {};
  tree.loadingDirs = {};
  tree.dirErrors = {};
  vi.clearAllMocks();
});

describe("a language query over a directory that cannot be listed", () => {
  test("queries the server without walking the file browser or counting individual files", async () => {
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(mount(SearchPanel, { target }) as Record<string, unknown>);
    await tick();

    typeQuery(target, "language:rust");
    await settle();

    expect(api.searchLanguage).toHaveBeenCalledWith("rust", 0, expect.any(AbortSignal));
    expect(api.list).not.toHaveBeenCalled();
    expect(api.reportFile).not.toHaveBeenCalled();
    expect(target.textContent).toContain("main.rs");
  });
});
