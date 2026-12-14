// The visible Search slides in a window share one stream. A replacement
// becomes authoritative only on done; a first load may paint its partial tree.
import { api } from "../api/client";
import type { IndexActivity, IndexingEvent, IndexingStateNode } from "../api/types";
import { IndexSpine } from "../graph/indexingSpine";

export class IndexingCache {
  tree = $state.raw<IndexSpine | null>(null);
  loading = $state(false);
  error = $state<string | null>(null);
  activity = $state<IndexActivity>("idle");
  file = $state<string | null>(null);
  topology = $state(0);
  coverage = $state(0);
  revision = $state<string | undefined>();

  private readers = 0;
  private controller?: AbortController;
  private timer?: number;
  private frame?: number;
  private activitySeq = 0;
  private pendingFile: string | null = null;
  private clearPulse?: number;

  observe(): () => void {
    if (++this.readers === 1) {
      void this.refresh();
      this.timer = window.setInterval(() => void this.refresh(), 3000);
    }
    return () => {
      if (--this.readers) return;
      window.clearInterval(this.timer);
      window.clearTimeout(this.clearPulse);
      if (this.frame !== undefined) cancelAnimationFrame(this.frame);
      this.frame = undefined;
      this.controller?.abort();
      this.controller = undefined;
      this.loading = false;
      this.file = null;
      this.activity = "idle";
      if (!this.revision) this.tree = null;
    };
  }

  /// A burst of file events costs one paint per frame. Keep a brief
  /// incremental edit perceptible even if it finishes before the next frame.
  progress(file: string | null): void {
    if (!this.readers) return;
    this.activitySeq++;
    window.clearTimeout(this.clearPulse);
    if (file === null) {
      this.clearPulse = window.setTimeout(() => {
        this.pendingFile = this.file = null;
        this.activity = "idle";
      }, 450);
      return;
    }
    this.pendingFile = file;
    if (this.frame !== undefined) return;
    this.frame = requestAnimationFrame(() => {
      this.frame = undefined;
      this.file = this.pendingFile;
      this.activity = "indexing";
    });
  }

  private async refresh(): Promise<void> {
    if (this.controller) return;
    const controller = this.controller = new AbortController();
    const { signal } = controller;
    const seq = this.activitySeq;
    let mode: "replace" | "patch" | "unchanged" | undefined;
    let revision: string | undefined;
    let next: IndexSpine | undefined;
    const changed: IndexingStateNode[] = [];
    let lastDraw = -Infinity;
    this.loading = true;
    try {
      await api.indexingState({
        since: this.revision, signal,
        onEvent: (event: IndexingEvent) => {
          signal.throwIfAborted();
          if (revision !== undefined) throw new Error("Extra data after directory stream");
          if (event.type === "error") throw new Error(event.error);
          if (event.type === "meta") {
            mode = event.mode;
            if (mode === "replace") next = new IndexSpine();
            if (seq === this.activitySeq) {
              this.activity = event.activity;
              this.file = event.file;
            }
          } else if (event.type === "nodes" && mode === "replace" && next) {
            for (const row of event.nodes) next.put(row);
            if (!this.revision && performance.now() - lastDraw >= 100) {
              this.tree = next;
              this.topology++;
              lastDraw = performance.now();
            }
          } else if (event.type === "nodes" && mode === "patch" && this.tree) {
            for (const row of event.nodes) changed.push(row);
          } else if (event.type === "done" && mode) {
            revision = event.revision;
          } else {
            throw new Error("Unexpected directory stream event");
          }
        },
      });
      signal.throwIfAborted();
      if (!revision || (!next && !this.tree)) throw new Error("Incomplete directory stream");
      if (next) {
        this.tree = next;
        this.topology++;
      } else if (changed.length && this.tree) {
        for (const row of changed) this.tree.put(row);
        this.coverage++;
      }
      this.revision = revision;
      this.error = null;
    } catch (err) {
      if (!signal.aborted) {
        this.error = (err as Error).message;
        controller.abort();
      }
    } finally {
      if (this.controller === controller) {
        this.controller = undefined;
        this.loading = false;
      }
    }
  }
}

export const indexingCache = new IndexingCache();
