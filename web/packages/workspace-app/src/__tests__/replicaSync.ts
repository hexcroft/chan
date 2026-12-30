// Doubles for the tests of pumped hubs through the real tab, registry and sync modules: a document socket installed through the transport's socket factory, a stubbed read for the tab's load, and helpers that make a pumped tab's socket live and land its pushes as the server does.

import { expect, vi } from "vitest";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import type { PushFrame } from "../state/replica/wire";
import { replicaReading } from "../state/tabDocs.svelte";
import { reloadTabFromDisk, type FileTab } from "../state/tabs.svelte";
import { echo, errorFrame, hello, L1, pushOk, resume, snapshot } from "./replicaPump";
import { fileTab, readTab } from "./tabs";

export { L1 };
export const CAP = 2097152;
export const PATH = "notes/a.md";

/// A browser socket as the transport's factory hands one out: what the page sends is recorded, and the test delivers what the server says.
export class DocSocket {
  readonly sent: unknown[] = [];
  closed = false;
  readyState = 1;
  onopen: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: ((e: { code: number }) => void) | null = null;

  constructor(readonly url: string) {}

  send(text: string): void {
    this.sent.push(JSON.parse(text));
  }

  close(): void {
    this.closed = true;
  }

  deliver(...frames: unknown[]): void {
    for (const f of frames) this.onmessage?.({ data: JSON.stringify(f) });
  }

  pushes(): PushFrame[] {
    return this.sent.filter((f): f is PushFrame => (f as { type?: unknown }).type === "push");
  }

  lastPush(): PushFrame {
    const all = this.pushes();
    if (all.length === 0) throw new Error("no push sent");
    return all[all.length - 1]!;
  }

  param(name: string): string | null {
    return new URL(this.url).searchParams.get(name);
  }
}

/// Every document socket opened since `installDocSockets`, in order.
export const docSockets: DocSocket[] = [];

export function installDocSockets(): void {
  docSockets.length = 0;
  setSocketFactory((url) => {
    const s = new DocSocket(url);
    if (new URL(url).pathname.endsWith("/api/doc/ws")) docSockets.push(s);
    return s as unknown as WebSocket;
  });
}

/// As `installDocSockets`, for a page whose other sockets a backend of its own answers: only a document socket is a fake, and `rest` makes every other one.
export function installDocSocketsOver(rest: (url: string) => WebSocket): void {
  docSockets.length = 0;
  setSocketFactory((url) => {
    if (!new URL(url).pathname.endsWith("/api/doc/ws")) return rest(url);
    const s = new DocSocket(url);
    docSockets.push(s);
    return s as unknown as WebSocket;
  });
}

export function lastDocSocket(): DocSocket {
  const s = docSockets[docSockets.length - 1];
  // An assertion, so a test whose page dialed no socket fails as a test, not as a crash of its helper.
  if (s === undefined) expect.fail("no document socket opened");
  return s;
}

/// A read of `content` at `path`, at version 1 of the server object L1.
export function answer(path: string, content: string, extra: Partial<FileResponse> = {}): FileResponse {
  return {
    path, content, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true,
    max_editable_bytes: CAP, ...extra,
  };
}

/// A clean tab with nothing loaded yet.
export function blank(id: string, path = PATH, over: Partial<FileTab> = {}): FileTab {
  return fileTab({ id, path, content: "", saved: "", mode: "source", ...over });
}

/// Reads `content` into tab `id` as a Reload does.
export async function load(id: string, content: string, extra: Partial<FileResponse> = {}) {
  vi.spyOn(api, "readStream").mockResolvedValue(answer(readTab(id)!.path, content, extra));
  await reloadTabFromDisk(id);
}

/// Answers the newest socket's attach at the load's base: the socket is live.
export function goLive(s = lastDocSocket(), version = 1): DocSocket {
  s.deliver(hello(), resume(version, L1));
  return s;
}

/// Answers the newest socket's first attach of a load whose read named no version, as a backend with no document sessions leaves it: the server's snapshot of `text`, the text that load read, at version 1 of L1. The socket is live.
export function goLiveOver(text: string, s = lastDocSocket()): DocSocket {
  s.deliver(hello(), snapshot(text, 1, "first", "unknown"));
  return s;
}

/// Commits the socket's last push as the server does: its echo, then `push-ok` at the new head.
export function land(s = lastDocSocket()): PushFrame {
  const p = s.lastPush();
  s.deliver(echo(p), pushOk(p.version + p.updates.length, p.epoch));
  return p;
}

/// Lets queued microtasks and promise continuations run.
export async function turns(n = 20): Promise<void> {
  for (let i = 0; i < n; i += 1) await Promise.resolve();
}

/// Says that the file of pumped tab `id` is gone as a server whose file is gone does: `word` delivers what starts the pump's check (a `removed`, a refused attach), the files route then finds no file (unless the test answers `api.probeFile` itself), and each attach the pump sends after the word is refused, until the tab reads missing. `settle` lets the page's own turns run between answers. A pump that went missing on the word itself is left as it is.
export async function proveGone(id: string, word: () => unknown, settle: () => Promise<void> = turns): Promise<void> {
  const probe = vi.isMockFunction(api.probeFile) ? null : vi.spyOn(api, "probeFile").mockResolvedValue("absent");
  const from = docSockets.length;
  const refused = new Set<DocSocket>();
  try {
    await word();
    for (let i = 0; i < 20 && replicaReading(id)?.missing !== true; i += 1) {
      await settle();
      for (const s of docSockets.slice(from)) {
        if (s.closed || refused.has(s)) continue;
        refused.add(s);
        s.deliver(hello(), errorFrame("attach-failed"));
      }
    }
  } finally {
    probe?.mockRestore();
  }
}
