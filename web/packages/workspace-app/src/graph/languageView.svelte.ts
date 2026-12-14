import { api } from "../api/client";
import { ApiError } from "../api/errors";
import type { LanguageGraphDetail } from "../api/types";
import type { CanvasNode } from "./canvasNodes";
import { LANGUAGE_PAGE, languageTree, rankDirectories, type LanguageMetric } from "./languageTree";

export type LanguageInspectorReport = Pick<LanguageView, "detail" | "error" | "ranked">;

/// A language's directory weights and the inspector come from the same
/// report. Only a drilldown requests individual paths, one page at a time.
export class LanguageView {
  private settings = 0;
  private requested: string | null = null;
  detail = $state.raw<LanguageGraphDetail | null>(null);
  error = $state<string | null>(null);
  metric = $state<LanguageMetric>("files");
  focus = $state<string | null>(null);
  offset = $state(0);
  directory = $state<string | null>(null);
  page = $state.raw<{ paths: string[]; more: boolean } | null>(null);
  pending = $state(false);
  filePending = $state(false);
  loading = $derived(this.pending || this.filePending);

  ranked = $derived(rankDirectories(this.detail?.directories ?? [], this.metric));
  private rows = $derived(this.ranked.slice(this.offset, this.offset + LANGUAGE_PAGE));
  projection = $derived.by(() => {
    // Keep the shared graph's file fan off the canvas while the first
    // report is outstanding or failed. A missing report falls back to the
    // workspace graph, which can still have a language node.
    if (!this.detail) return this.pending || this.error ? languageTree([], this.metric) : null;
    if (this.directory !== null) return languageTree([], this.metric, this.page?.paths ?? []);
    return languageTree(this.rows, this.metric);
  });
  scopeKey = $derived(JSON.stringify([this.detail?.language, this.directory, this.offset]));
  focused = $derived(this.projection?.nodes.find((n) => n.id === this.focus));
  count = $derived(this.directory === null ? this.rows.length : this.page?.paths.length ?? 0);
  more = $derived(this.directory === null
    ? this.offset + this.count < this.ranked.length
    : !!this.page?.more);

  languageNode = $derived.by<Extract<CanvasNode, { kind: "language" }> | null>(() => {
    if (!this.detail) return null;
    const { language, files, code } = this.detail;
    return { kind: "language", id: `language:${language}`, label: language, language, files, code };
  });

  load(name: string | null, visible: boolean, settings = 0): (() => void) | undefined {
    if (this.requested !== name || this.settings !== settings) {
      this.settings = settings;
      this.requested = name;
      this.detail = null;
      this.pending = false;
      this.show(null);
    }
    if (!name || !visible) return;
    const controller = new AbortController();
    const { signal } = controller;
    this.pending = true;
    this.error = null;
    // Depth only limits redundant ranked edges. Detail always holds every
    // matching directory, even for an answer over the graph listing cap.
    api.languageGraph({ language: name, depth: 1 }, signal).then((response) => {
      if (signal.aborted) return;
      this.detail = response.detail ?? null;
    }).catch((e) => {
      if (signal.aborted) return;
      this.detail = null;
      this.error = e instanceof ApiError && e.status === 409
        ? "Code reports are disabled." : "Language report unavailable.";
    }).finally(() => {
      if (!signal.aborted) this.pending = false;
    });
    return () => controller.abort();
  }

  loadFiles(visible: boolean): (() => void) | undefined {
    const language = this.detail?.language;
    const dir = this.directory;
    const offset = this.offset;
    if (!visible || !language || dir === null) {
      this.filePending = false;
      return;
    }
    const controller = new AbortController();
    const { signal } = controller;
    this.filePending = true;
    this.error = null;
    api.languageFiles(language, dir, offset, signal).then((page) => {
      if (!signal.aborted) this.page = page;
    }).catch(() => {
      if (!signal.aborted) this.error = "Language files unavailable.";
    }).finally(() => {
      if (!signal.aborted) this.filePending = false;
    });
    return () => controller.abort();
  }

  show(directory: string | null, offset = 0): void {
    if (directory !== null && this.directory === directory && this.offset === offset && this.page) {
      this.focus = null;
      return;
    }
    this.directory = directory;
    this.offset = offset;
    this.focus = null;
    this.page = null;
    this.error = null;
  }

  drill(): void {
    if (this.focused?.kind === "folder") this.show(this.focused.path);
  }
}
