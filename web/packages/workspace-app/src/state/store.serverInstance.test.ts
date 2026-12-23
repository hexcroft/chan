// @vitest-environment jsdom
//
// A remote `chan devserver run` bouncing (^C + re-run) would leave its window
// stale: the watch socket reconnects fine, but the new process has none of the
// old PTYs, so terminals sit stuck until a manual Cmd+R. On every watch-socket
// (re)connect the store reads /api/health's `instance` (a random id per
// process) and reloads the window when it changed. The read retries transient
// failures (a devserver behind a tunnel accepts the socket before its HTTP
// routes settle), and each (re)connect also re-resolves the extension catalog
// so mounted extension frames converge on fresh per-process capabilities even
// when the instance check cannot decide.
//
// The reload goes through `reloadWindowKeepingEdits()`, whose departure hooks
// keep each tab's recovery copy where no unload event is delivered and which
// asks a desktop or phone app first. While an open tab holds edits the server
// has not confirmed it waits, up to a fixed deadline from the first health
// read that saw the new process, since the tab's live session delivers them
// to the new process on its own and a reload hands them to a copy another
// window can claim. An edit made in the turn the tabs settled holds the
// reload back again, under the same deadline. A page the app keeps checks
// again at its next reconnect.

import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { api } from "../api/client";
import type { ReloadOutcome } from "../api/desktop";
import { ApiError } from "../api/errors";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { __testHealthInstanceWithRetry } from "./store.svelte";
import type { FileTab } from "./tabs.svelte";

/// The test runner's process, which hears a failed promise nobody handled;
/// jsdom's window does not.
const runner = globalThis as unknown as {
  process: {
    on: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
    off: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
  };
};

const socket = vi.hoisted(() => ({ ready: null as (() => void) | null }));
const native = vi.hoisted(() => ({
  isDesktop: vi.fn<() => boolean>(),
  returnToComputers: vi.fn<() => Promise<boolean>>(),
  /// What `reloadWindowKeepingEdits()` answers in place of the real one: a
  /// refusal, or an app that keeps the page; null runs the real one.
  reload: vi.fn<() => Promise<ReloadOutcome> | null>(),
  /// The hooks module the real reload runs. `vi.resetModules` keeps a
  /// mocked module, so every case reaches the one this factory saw.
  hooks: null as typeof import("../api/reloadHooks") | null,
}));

vi.mock("../api/desktop", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/desktop")>();
  native.hooks = await import("../api/reloadHooks");
  return {
    ...actual,
    isTauriDesktop: native.isDesktop,
    returnMobileToComputersIfSupported: native.returnToComputers,
    reloadWindowKeepingEdits: () => native.reload() ?? actual.reloadWindowKeepingEdits(),
  };
});

vi.mock("../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/client")>();
  return {
    ...actual,
    // The watch socket is the seam: every (re)connect calls its ready hook.
    openWatchSocket: (_onEvent: unknown, _onStatus: unknown, onReady?: () => void) => {
      socket.ready = onReady ?? null;
      return Object.assign(() => {}, {
        subscribeDir() {},
        unsubscribeDir() {},
        reportTransfers() {},
      });
    },
  };
});

describe("a watch-socket (re)connect", () => {
  let reload: ReturnType<typeof vi.fn>;
  let originalLocation: Location;
  let client: typeof import("../api/client");
  let lifecycle: typeof import("./windowLifecycle.svelte");
  let timers: TimerTrack | null = null;

  /// A fresh store (so no instance is remembered yet) and its first connect.
  async function connect(): Promise<void> {
    const store = await import("./store.svelte");
    store.resumeWatcher();
    await reconnect();
  }

  async function reconnect(): Promise<void> {
    socket.ready?.();
    await vi.waitFor(() => expect(client.api.health).toHaveBeenCalled());
    await new Promise((resolve) => setTimeout(resolve, 0));
  }

  beforeEach(async () => {
    timers = trackTimers();
    vi.resetModules();
    native.isDesktop.mockReset().mockReturnValue(false);
    native.returnToComputers.mockReset().mockResolvedValue(false);
    native.reload.mockReset().mockReturnValue(null);
    client = await import("../api/client");
    lifecycle = await import("./windowLifecycle.svelte");
    vi.spyOn(client.api, "terminalRoster").mockResolvedValue({ sessions: [] } as never);
    vi.spyOn(client.api, "extensions").mockResolvedValue([]);
    vi.spyOn(client.api, "list").mockResolvedValue([]);
    vi.spyOn(client.api, "getSession").mockResolvedValue(null);
    reload = vi.fn();
    originalLocation = window.location;
    // jsdom's `location.reload` is non-configurable, so swap the object.
    Object.defineProperty(window, "location", {
      value: { ...originalLocation, reload },
      configurable: true,
      writable: true,
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    Object.defineProperty(window, "location", {
      value: originalLocation,
      configurable: true,
      writable: true,
    });
    vi.restoreAllMocks();
    timers?.release();
    timers = null;
  });

  test("to the same server process reloads nothing; the first only remembers it", async () => {
    const health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    health.mockClear();
    await reconnect();

    expect(reload).not.toHaveBeenCalled();
  });

  test("to a restarted server process reloads the window", async () => {
    const health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    health.mockClear();
    health.mockResolvedValue({ instance: " b " } as never);
    await reconnect();

    expect(reload).toHaveBeenCalledTimes(1);
  });

  test("does not reload a window the leader ended", async () => {
    const health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    lifecycle.markWindowDiscarded();
    health.mockClear();
    health.mockResolvedValue({ instance: "b" } as never);
    await reconnect();

    expect(reload).not.toHaveBeenCalled();
  });

  test.each(["pending", "failed"] as const)("does not reload a discarded native page while return to Computers is %s", async (navigation) => {
    native.isDesktop.mockReturnValue(true);
    if (navigation === "pending") native.returnToComputers.mockReturnValue(new Promise(() => {}));
    const health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    let late: (value: { instance: string }) => void = () => {};
    health.mockReturnValueOnce(new Promise((resolve) => (late = resolve)) as never);
    socket.ready?.();
    await vi.waitFor(() => expect(health).toHaveBeenCalledTimes(2));

    const store = await import("./store.svelte");
    await store.onWatchEvent({ type: "window_command", window_id: client.sessionWindowId(), command: "window_discarded" });
    expect(native.returnToComputers).toHaveBeenCalledTimes(1);
    expect(lifecycle.isWindowEnded()).toBe(false); // The native branch has no browser cover.
    expect(store.isWindowDiscardedByLibrary()).toBe(true);
    late({ instance: "b" });
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(reload).not.toHaveBeenCalled();
    expect(store.isWindowDiscardedByLibrary()).toBe(true);
  });

  test("reloads a hidden window when shown after a server restart", async () => {
    const health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    lifecycle.markWindowHidden();
    health.mockClear();
    health.mockResolvedValue({ instance: "b" } as never);
    await reconnect();
    expect(reload).not.toHaveBeenCalled();

    const store = await import("./store.svelte");
    store.onWatchEvent({ type: "window_command", window_id: client.sessionWindowId(), command: "window_shown" });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(lifecycle.windowLifecycle.ended).toBeNull();
    expect(reload).toHaveBeenCalledTimes(1);
  });

  test("followed by a show of the hidden window on the same server process reloads nothing", async () => {
    vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    lifecycle.markWindowHidden();

    const store = await import("./store.svelte");
    store.onWatchEvent({ type: "window_command", window_id: client.sessionWindowId(), command: "window_shown" });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(lifecycle.windowLifecycle.ended).toBeNull();
    expect(reload).not.toHaveBeenCalled();
  });

  test("drops a superseded check's late answer", async () => {
    const health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    // A reconnect whose health read is slow, then another that answers first.
    let late: (value: { instance: string }) => void = () => {};
    health.mockReset();
    health.mockReturnValueOnce(new Promise((resolve) => (late = resolve)) as never);
    health.mockResolvedValueOnce({ instance: "a" } as never);
    socket.ready?.();
    await reconnect();
    late({ instance: "b" });
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(reload).not.toHaveBeenCalled();
  });

  test("to a restarted server process reloads through the departure hooks, with no unload event", async () => {
    const health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    const order: string[] = [];
    const unhook = native.hooks!.registerBeforeReloadHook(() => order.push("departure hooks"));
    reload.mockImplementation(() => order.push("reload"));
    const unload = (event: Event) => order.push(event.type);
    window.addEventListener("beforeunload", unload);
    window.addEventListener("pagehide", unload);
    try {
      health.mockResolvedValue({ instance: "b" } as never);
      await reconnect();

      expect(order).toEqual(["departure hooks", "reload"]);
    } finally {
      unhook();
      window.removeEventListener("beforeunload", unload);
      window.removeEventListener("pagehide", unload);
    }
  });

  describe("while an open tab holds edits the server has not confirmed", () => {
    let health: MockInstance<typeof api.health>;
    let tab: FileTab;

    /// Connect to process "a", open a tab whose text the file does not hold,
    /// and start the clock at zero.
    beforeEach(async () => {
      health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
      await connect();
      const tabs = await import("../__tests__/tabs");
      const pane = tabs.resetLayout([tabs.fileTab({ content: "edited", saved: "saved" })]);
      tab = pane.tabs[0] as FileTab;
      vi.useFakeTimers();
    });

    /// Run what a check needs no timer for: the health read, the decision and
    /// the effects it schedules.
    async function drain(): Promise<void> {
      for (let i = 0; i < 50; i += 1) await Promise.resolve();
    }

    /// A (re)connect whose health read answers `instance`.
    async function reconnectTo(instance: string): Promise<void> {
      health.mockResolvedValue({ instance } as never);
      socket.ready?.();
      await drain();
    }

    async function showWindow(): Promise<void> {
      const store = await import("./store.svelte");
      store.onWatchEvent({ type: "window_command", window_id: client.sessionWindowId(), command: "window_shown" });
      await drain();
    }

    async function settleTab(): Promise<void> {
      tab.saved = tab.content;
      await drain();
    }

    test("waits, and reloads as soon as the tab settles", async () => {
      await reconnectTo("b");
      expect(reload).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(4_000);
      expect(reload).not.toHaveBeenCalled();

      await settleTab();

      expect(reload).toHaveBeenCalledTimes(1);
    });

    test("reloads at the deadline, 10 s after the first health read that saw the new process", async () => {
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(9_999);
      expect(reload).not.toHaveBeenCalled();

      await vi.advanceTimersByTimeAsync(1);

      expect(reload).toHaveBeenCalledTimes(1);
    });

    test("a reconnect or a show while it waits neither moves the deadline nor reloads twice", async () => {
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(6_000);
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(2_000);
      await showWindow();
      await vi.advanceTimersByTimeAsync(1_999);
      expect(reload).not.toHaveBeenCalled();

      await vi.advanceTimersByTimeAsync(1);
      expect(reload).toHaveBeenCalledTimes(1);

      await vi.advanceTimersByTimeAsync(20_000);
      await settleTab();
      expect(reload).toHaveBeenCalledTimes(1);
    });

    test("ends with no reload when the old process answers again", async () => {
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(3_000);
      await reconnectTo("a");

      await vi.advanceTimersByTimeAsync(20_000);
      await settleTab();

      expect(reload).not.toHaveBeenCalled();
    });

    test("ends with no reload when the leader discards the window", async () => {
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(2_000);
      lifecycle.markWindowDiscarded();
      await drain();

      await vi.advanceTimersByTimeAsync(20_000);
      await settleTab();

      expect(reload).not.toHaveBeenCalled();
    });

    test("a window hidden while it waits waits again from its show", async () => {
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(2_000);
      lifecycle.markWindowHidden();
      await drain();
      await vi.advanceTimersByTimeAsync(3_000);
      await showWindow();

      await vi.advanceTimersByTimeAsync(9_999);
      expect(reload).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(1);
      expect(reload).toHaveBeenCalledTimes(1);
    });

    test("an edit made in the turn the tab settled holds the reload back until that edit settles", async () => {
      const { flushSync } = await import("svelte");
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(4_000);
      // The watch hears of the settle at once, and the edit lands before what it queued runs.
      flushSync(() => {
        tab.saved = tab.content;
      });
      tab.content += " and edited again";
      await drain();
      const held = reload.mock.calls.length;
      await vi.advanceTimersByTimeAsync(5_000);
      const waiting = reload.mock.calls.length;

      await settleTab();

      expect({ held, waiting, settled: reload.mock.calls.length }).toEqual({ held: 0, waiting: 0, settled: 1 });
    });

    test("an edit made in the turn the tab settled leaves the first deadline standing", async () => {
      const { flushSync } = await import("svelte");
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(4_000);
      flushSync(() => {
        tab.saved = tab.content;
      });
      tab.content += " and edited again";
      await drain();
      await vi.advanceTimersByTimeAsync(5_999);
      const before = reload.mock.calls.length;

      await vi.advanceTimersByTimeAsync(1);
      const at = reload.mock.calls.length;
      await vi.advanceTimersByTimeAsync(20_000);

      expect({ before, at, after: reload.mock.calls.length }).toEqual({ before: 0, at: 1, after: 1 });
    });

    test("a window hidden in the same turn as the deadline does not reload", async () => {
      await reconnectTo("b");
      await vi.advanceTimersByTimeAsync(9_999);
      lifecycle.markWindowHidden();
      // Synchronously, so the deadline comes before the effects hear of the hide.
      vi.advanceTimersByTime(1);
      await drain();

      expect(reload).not.toHaveBeenCalled();
    });
  });

  describe.each([
    ["refuses the reload", () => Promise.reject(new Error("the app kept the page"))],
    ["keeps the page", () => Promise.resolve("stayed" as const)],
  ] as const)("a page whose app %s", (_case, answer) => {
    let health: MockInstance<typeof api.health>;
    let unhandled: unknown[];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);

    /// Connect to process "a", then reconnect to process "b", whose reload
    /// the app answers with `answer`.
    beforeEach(async () => {
      health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
      await connect();
      unhandled = [];
      runner.process.on("unhandledRejection", onUnhandled);
      vi.spyOn(console, "warn").mockImplementation(() => {});
      native.reload.mockImplementationOnce(answer);
      health.mockResolvedValue({ instance: "b" } as never);
      await reconnect();
      // Node reports an unhandled rejection once the microtasks have run.
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    afterEach(() => {
      runner.process.off("unhandledRejection", onUnhandled);
    });

    test("stays, and the next reconnect to the new process asks again", async () => {
      expect(native.reload).toHaveBeenCalledTimes(1);
      expect(reload).not.toHaveBeenCalled();
      expect(unhandled).toEqual([]);

      await reconnect();

      expect(native.reload).toHaveBeenCalledTimes(2);
      expect(reload).toHaveBeenCalledTimes(1);
    });

    test("still stands on the process it booted on", async () => {
      health.mockResolvedValue({ instance: "a" } as never);
      await reconnect();

      expect(native.reload).toHaveBeenCalledTimes(1);
      expect(reload).not.toHaveBeenCalled();
    });
  });

  test("a reconnect while the app is asked about the reload does not ask again", async () => {
    const health = vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    native.reload.mockImplementation(() => new Promise<ReloadOutcome>(() => {}));
    health.mockResolvedValue({ instance: "b" } as never);
    await reconnect();
    await reconnect();

    expect(native.reload).toHaveBeenCalledTimes(1);
  });

  test("re-resolves the extension catalog every time", async () => {
    vi.spyOn(client.api, "health").mockResolvedValue({ instance: "a" } as never);
    await connect();
    await vi.waitFor(() => expect(client.api.extensions).toHaveBeenCalledTimes(1));
    await reconnect();

    await vi.waitFor(() => expect(client.api.extensions).toHaveBeenCalledTimes(2));
  });
});

describe("healthInstanceWithRetry", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  test("retries transient failures, then returns the trimmed instance", async () => {
    vi.useFakeTimers();
    const health = vi
      .spyOn(api, "health")
      .mockRejectedValueOnce(new ApiError(503, "unavailable"))
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockResolvedValueOnce({ instance: " x1 " });
    const promise = __testHealthInstanceWithRetry();
    await vi.runAllTimersAsync();
    await expect(promise).resolves.toBe("x1");
    expect(health).toHaveBeenCalledTimes(3);
  });

  test("a non-transient failure throws immediately, no retry", async () => {
    const health = vi
      .spyOn(api, "health")
      .mockRejectedValue(new ApiError(404, "not found"));
    await expect(__testHealthInstanceWithRetry()).rejects.toMatchObject({
      status: 404,
    });
    expect(health).toHaveBeenCalledTimes(1);
  });

  test("persistent transient failure gives up after 5 attempts", async () => {
    vi.useFakeTimers();
    const health = vi
      .spyOn(api, "health")
      .mockRejectedValue(new ApiError(502, "bad gateway"));
    const promise = __testHealthInstanceWithRetry();
    const rejection = expect(promise).rejects.toMatchObject({ status: 502 });
    await vi.runAllTimersAsync();
    await rejection;
    expect(health).toHaveBeenCalledTimes(5);
  });
});
