// A fake chan-desktop for the page's close controller: the invokes the page
// sends, answered per command (by default as a desktop with the close
// preflight answers), and the two host events dispatched on the window as
// the desktop's evaluated scripts dispatch them. Nothing here is a real host;
// a test reads what the page sent and drives what the host would send next.
//
// One rule of the desktop's is kept here whatever a test answers: a prepared
// close decision is answered once, and only by an answer that states the
// occupancy and the edit revision the page stated when it asked for the
// decision, a revision left out being no match for one that was stated. Any
// other answer is `stale`, as the desktop answers it, and the terminal exit
// the decision held stays pending.

import { vi, type Mock } from "vitest";

type W = Window & typeof globalThis & { __TAURI__?: unknown; __TAURI_INTERNALS__?: unknown };

/// The commands a desktop with the close preflight and its native join
/// advertises.
export const PREFLIGHT_COMMANDS = [
  "native_vocabulary",
  "close_preflight_register",
  "close_preflight_ack",
  "close_preflight_report",
  "close_preflight_finalized",
  "prepare_window_close",
  "answer_window_close",
  "hide_window_from_close_confirm",
  "request_tmux_detach",
  "reload_window",
];

/// A desktop older than the preflight: it reads the vocabulary and lacks the
/// registration.
export const OLDER_COMMANDS = ["native_vocabulary", "prepare_window_close", "answer_window_close", "reload_window"];

export type Responder = (args: unknown) => unknown;

export interface FakeHost {
  readonly invoke: Mock<(cmd: string, args?: unknown) => Promise<unknown>>;
  /// Answer `cmd` with `respond` from now on (a thrown error or a rejected
  /// promise rejects the invoke).
  answer(cmd: string, respond: Responder): void;
  /// The arguments of every `cmd` invoke so far, in order.
  sent(cmd: string): unknown[];
  /// Every command invoked so far, in order.
  commands(): string[];
  /// The reports the page sent.
  reports(): Array<Record<string, unknown>>;
  /// The finalize replies the page sent.
  replies(): Array<Record<string, unknown>>;
  /// The ids of the decisions the desktop took a Keep for (an answer with
  /// `close: false` that matched what the decision was prepared for), in
  /// order.
  keeps(): string[];
  /// The ids of the decisions holding a terminal exit that the desktop let
  /// go of when it took their Keep, in order.
  exitsConsumed(): string[];
  /// Dispatch a `chan:close-preflight` request.
  request(detail: Record<string, unknown>): void;
  /// Dispatch a `chan:close-preflight-finalize` step.
  finalize(detail: Record<string, unknown>): void;
  /// Remove the desktop's globals.
  remove(): void;
}

export interface FakeHostOptions {
  /// The window's label: a managed library window by default.
  label?: string;
  /// The advertised commands; null makes the vocabulary read fail.
  commands?: string[] | null;
  /// Install a Tauri event bridge whose listeners `emit` reaches.
  events?: boolean;
}

const listeners = new Map<string, Set<(e: { payload: unknown }) => void>>();

/// Emit a Tauri event to the page's listeners.
export function emitHostEvent(event: string, payload: unknown): void {
  for (const handler of [...(listeners.get(event) ?? [])]) handler({ payload });
}

export function fakeHost(options: FakeHostOptions = {}): FakeHost {
  const label = options.label ?? "lib-0a1b2c3d::w-1";
  const responders = new Map<string, Responder>();
  responders.set("native_vocabulary", () => {
    if (options.commands === null) throw new Error("native_vocabulary failed");
    return { version: "0.140.0", build: "t", commands: options.commands ?? PREFLIGHT_COMMANDS };
  });
  responders.set("close_preflight_register", () => ({ replacementGeneration: 0, latestReadySequence: null }));
  // The decisions prepared and not answered yet, each with what the page
  // stated when it asked; a desktop without the native join compares none
  // of it, so its decisions are not kept here.
  const pending = new Map<string, { occupancy: unknown; documentEditRevision: unknown; exit: boolean }>();
  const keeps: string[] = [];
  const exitsConsumed: string[] = [];
  const invoke = vi.fn(async (cmd: string, args?: unknown) => {
    const respond = responders.get(cmd);
    if (cmd === "answer_window_close") {
      const answer = (args ?? {}) as { decision?: string; occupancy?: unknown; documentEditRevision?: unknown; close?: boolean };
      const prepared = answer.decision === undefined ? undefined : pending.get(answer.decision);
      if (prepared !== undefined) {
        pending.delete(answer.decision!);
        if (prepared.occupancy !== answer.occupancy || prepared.documentEditRevision !== answer.documentEditRevision) return "stale";
        if (answer.close === false) {
          keeps.push(answer.decision!);
          if (prepared.exit) exitsConsumed.push(answer.decision!);
          if (!respond) return "kept";
        }
      }
    }
    const answered = respond ? await respond(args) : undefined;
    if (cmd === "prepare_window_close") {
      const stated = (args ?? {}) as { occupancy?: unknown; documentEditRevision?: unknown };
      const made = answered as { id?: unknown; terminal_exit?: unknown; close_redirects_to_host?: unknown } | null | undefined;
      if (made && typeof made.id === "string" && typeof made.close_redirects_to_host === "boolean") {
        pending.set(made.id, {
          occupancy: stated.occupancy,
          documentEditRevision: stated.documentEditRevision,
          exit: made.terminal_exit === true,
        });
      }
    }
    return answered;
  });
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: { invoke, metadata: { currentWindow: { label }, currentWebview: { label } } },
    configurable: true,
  });
  listeners.clear();
  if (options.events) {
    Object.defineProperty(window, "__TAURI__", {
      configurable: true,
      value: {
        event: {
          listen: async (event: string, handler: (e: { payload: unknown }) => void) => {
            let set = listeners.get(event);
            if (!set) listeners.set(event, (set = new Set()));
            set.add(handler);
            return () => set!.delete(handler);
          },
        },
      },
    });
  }
  const sent = (cmd: string) => invoke.mock.calls.filter(([c]) => c === cmd).map(([, a]) => a);
  return {
    invoke,
    answer: (cmd, respond) => responders.set(cmd, respond),
    sent,
    commands: () => invoke.mock.calls.map(([c]) => c),
    reports: () => sent("close_preflight_report").map((a) => (a as { report: Record<string, unknown> }).report),
    replies: () => sent("close_preflight_finalized").map((a) => (a as { reply: Record<string, unknown> }).reply),
    keeps: () => [...keeps],
    exitsConsumed: () => [...exitsConsumed],
    request: (detail) => window.dispatchEvent(new CustomEvent("chan:close-preflight", { detail })),
    finalize: (detail) => window.dispatchEvent(new CustomEvent("chan:close-preflight-finalize", { detail })),
    remove: () => {
      delete (window as W).__TAURI_INTERNALS__;
      delete (window as W).__TAURI__;
      listeners.clear();
    },
  };
}

export interface Deferred<T> {
  promise: Promise<T>;
  resolve(value: T): void;
  reject(error: unknown): void;
}

export function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/// Let pending promise continuations run.
export async function microtasks(turns = 20): Promise<void> {
  for (let i = 0; i < turns; i += 1) await Promise.resolve();
}
