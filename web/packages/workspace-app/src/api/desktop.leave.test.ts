// @vitest-environment jsdom
//
// Commands that leave the page. A phone app asks the page about unconfirmed
// edits before it leaves and answers whether the page went; a page that the
// app kept stays live and tries nothing else. A reload from a page registered
// for the close preflight is the host's alone; a page that does not know
// where it stands, because its registration failed or the app's vocabulary
// cannot be read, does not reload at all; and an app with the preflight that
// refused a reload is never overruled by a browser reload.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  abandonDevserverForWindow,
  createNativeLibraryWindow,
  focusNativeLibraryWindow,
  openNewWindow,
  reconnectDevserverForWindow,
  registerClosePreflight,
  reloadWindow,
  returnMobileToComputersIfSupported,
  setClosePreflightStanding,
  showComputersForWindow,
  toggleLauncherPanel,
} from "./desktop";
import { hostVocabulary, resetHostVocabularyForTests } from "./nativeVocabulary";
import { registerBeforeReloadHook, registerPreRecoveryFlushHook } from "./reloadHooks";

type W = Window & typeof globalThis & { __TAURI__?: unknown; __TAURI_INTERNALS__?: unknown };

const MODERN_PHONE = ["native_vocabulary", "close_preflight_register", "mobile_back_to_computers", "mobile_recover_connection", "reload_window"];
const OLDER_PHONE = MODERN_PHONE.filter((cmd) => cmd !== "close_preflight_register");

function phoneShell(invoke: (cmd: string, args?: unknown) => Promise<unknown>): void {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: { invoke, metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } } },
    configurable: true,
  });
}

function desktopShell(invoke: (cmd: string, args?: unknown) => Promise<unknown>): void {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: { invoke, metadata: { currentWindow: { label: "lib-0a1b::w-1" }, currentWebview: { label: "lib-0a1b::w-1" } } },
    configurable: true,
  });
}

let reloadSpy: ReturnType<typeof vi.fn>;
let originalLocation: Location;
const order: string[] = [];
let unhook: Array<() => void> = [];

beforeEach(() => {
  resetHostVocabularyForTests();
  order.length = 0;
  reloadSpy = vi.fn(() => order.push("browser reload"));
  originalLocation = window.location;
  // jsdom's `window.location.reload` is not configurable, so the whole
  // object is swapped.
  Object.defineProperty(window, "location", {
    value: { ...originalLocation, reload: reloadSpy },
    configurable: true,
    writable: true,
  });
  unhook = [
    registerPreRecoveryFlushHook(() => order.push("pre-recovery flush")),
    registerBeforeReloadHook(() => order.push("departure hooks")),
  ];
});

afterEach(() => {
  for (const off of unhook) off();
  delete (window as W).__TAURI__;
  delete (window as W).__TAURI_INTERNALS__;
  Object.defineProperty(window, "location", { value: originalLocation, configurable: true, writable: true });
  resetHostVocabularyForTests();
  vi.restoreAllMocks();
});

/// A phone app offering recovery and the preflight, whose `reload_window`
/// answers `reload()`; its vocabulary is already read, as a booted page's is.
async function modernPhone(reload: () => Promise<unknown>, commands = MODERN_PHONE): Promise<ReturnType<typeof vi.fn>> {
  const invoke = vi.fn(async (cmd: string) => {
    if (cmd === "native_vocabulary") return { version: "0.140.0", build: "t", commands };
    order.push(cmd);
    if (cmd === "reload_window") return reload();
    return undefined;
  });
  phoneShell(invoke);
  await hostVocabulary();
  return invoke;
}

/// Run `body` with the page at `standing`, and leave the page undeclared
/// after it, as every other case here expects.
async function atStanding(
  standing: "registered" | "indeterminate",
  body: () => Promise<void>,
  retry: (() => void) | null = null,
): Promise<void> {
  setClosePreflightStanding(standing, retry);
  try {
    await body();
  } finally {
    setClosePreflightStanding("undeclared");
  }
}

describe("reload from a registered page", () => {
  test("runs no early hook and no recovery, and leaves the reload to the host", async () => {
    const invoke = await modernPhone(async () => ({ outcome: "navigated" }));
    await atStanding("registered", async () => {
      await reloadWindow();
    });

    expect(order).toEqual(["reload_window"]);
    expect(invoke).toHaveBeenLastCalledWith("reload_window", { tokenStored: false });
  });

  test("a page the host kept stays, with no browser reload", async () => {
    await modernPhone(async () => ({ outcome: "stayed_on_page", reason: "user_cancelled" }));
    await atStanding("registered", async () => {
      await expect(reloadWindow()).resolves.toBeUndefined();
    });

    expect(order).toEqual(["reload_window"]);
    expect(reloadSpy).not.toHaveBeenCalled();
  });

  test("a refused reload rejects with its reason, with no browser reload", async () => {
    await modernPhone(async () => {
      throw "reload busy";
    });
    await atStanding("registered", async () => {
      await expect(reloadWindow()).rejects.toThrow("reload busy");
    });

    expect(order).toEqual(["reload_window"]);
    expect(reloadSpy).not.toHaveBeenCalled();
  });
});

describe("reload from a page whose standing is unknown", () => {
  test("asks nothing, runs nothing, says why and asks for another try", async () => {
    const invoke = await modernPhone(async () => ({ outcome: "navigated" }));
    const retry = vi.fn();
    invoke.mockClear();
    await atStanding(
      "indeterminate",
      async () => {
        await expect(reloadWindow()).rejects.toThrow(
          "the app has not confirmed this window yet, so it was not reloaded",
        );
      },
      retry,
    );

    expect(invoke).not.toHaveBeenCalled();
    expect(order).toEqual([]);
    expect(reloadSpy).not.toHaveBeenCalled();
    expect(retry).toHaveBeenCalledTimes(1);
  });

  test("a retry handed over with another standing is not asked when a failed registration leaves the page unknown", async () => {
    const stale = vi.fn();
    phoneShell(async () => {
      throw "registration refused";
    });
    setClosePreflightStanding("undeclared", stale);
    try {
      await expect(registerClosePreflight({ documentId: "d", recoveryListenerReady: true })).rejects.toThrow();
      await expect(reloadWindow()).rejects.toThrow("the app has not confirmed this window yet");
    } finally {
      setClosePreflightStanding("undeclared");
    }
    expect(stale).not.toHaveBeenCalled();
  });
});

// A page that never registered goes by the app's vocabulary.
describe("reload from a page that never registered", () => {
  test("keeps the older path on an app older than the preflight: recovery and hooks first, and a browser reload after a refused one", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    await modernPhone(async () => {
      throw "reload_window failed";
    }, OLDER_PHONE);

    await expect(reloadWindow()).resolves.toBeUndefined();

    expect(order).toEqual([
      "pre-recovery flush",
      "mobile_recover_connection",
      "departure hooks",
      "reload_window",
      "browser reload",
    ]);
  });

  test("on an app with the preflight, a refused reload keeps the page with no browser reload", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    await modernPhone(async () => {
      throw "reload busy";
    });

    await expect(reloadWindow()).rejects.toThrow("reload busy");

    expect(order).toEqual(["pre-recovery flush", "mobile_recover_connection", "departure hooks", "reload_window"]);
    expect(reloadSpy).not.toHaveBeenCalled();
  });

  test("on a desktop with the preflight, the departure hooks run before the reload, and a refusal keeps the page with no browser reload", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") return { version: "0.140.0", build: "t", commands: ["close_preflight_register", "reload_window"] };
      order.push(cmd);
      if (cmd === "reload_window") throw "reload busy";
      return undefined;
    });
    desktopShell(invoke);
    await hostVocabulary();

    await expect(reloadWindow()).rejects.toThrow("reload busy");

    expect(order).toEqual(["departure hooks", "reload_window"]);
    expect(reloadSpy).not.toHaveBeenCalled();
  });

  test("a vocabulary that cannot be read leaves the page unknown: nothing runs, the reload says why, and the next reload reads it again", async () => {
    let readable = false;
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") {
        if (!readable) throw "Command native_vocabulary not allowed by ACL";
        return { version: "0.139.0", build: "t", commands: OLDER_PHONE };
      }
      order.push(cmd);
      return undefined;
    });
    phoneShell(invoke);

    await expect(reloadWindow()).rejects.toThrow("the app has not confirmed this window yet, so it was not reloaded");
    expect(order).toEqual([]);
    expect(reloadSpy).not.toHaveBeenCalled();

    readable = true;
    await expect(reloadWindow()).resolves.toBeUndefined();
    expect(order).toEqual(["pre-recovery flush", "mobile_recover_connection", "departure hooks", "reload_window"]);
    expect(invoke.mock.calls.filter(([cmd]) => cmd === "native_vocabulary")).toHaveLength(2);
  });

  test("a desktop vocabulary answer with no command list leaves the page unknown too", async () => {
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") return { version: "0.140.0", build: "t", commands: "close_preflight_register" };
      order.push(cmd);
      return undefined;
    });
    desktopShell(invoke);

    await expect(reloadWindow()).rejects.toThrow("the app has not confirmed this window yet, so it was not reloaded");

    expect(order).toEqual([]);
    expect(reloadSpy).not.toHaveBeenCalled();
  });
});

describe("return to Computers", () => {
  function phone(answer: () => unknown): ReturnType<typeof vi.fn> {
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") return { version: "0.140.0", build: "t", commands: MODERN_PHONE };
      return answer();
    });
    phoneShell(invoke);
    return invoke;
  }

  test("the user's return names no reason, and a forced one names the server's and the window", async () => {
    const invoke = phone(() => ({ outcome: "navigated" }));

    await expect(returnMobileToComputersIfSupported()).resolves.toBe(true);
    await expect(returnMobileToComputersIfSupported({ reason: "window_hidden", windowId: "w-1" })).resolves.toBe(true);
    await expect(returnMobileToComputersIfSupported({ reason: "window_discarded", windowId: "w-2" })).resolves.toBe(true);

    expect(invoke.mock.calls.filter(([cmd]) => cmd === "mobile_back_to_computers")).toEqual([
      ["mobile_back_to_computers", undefined],
      ["mobile_back_to_computers", { reason: "window_hidden", windowId: "w-1" }],
      ["mobile_back_to_computers", { reason: "window_discarded", windowId: "w-2" }],
    ]);
  });

  test("a page the app kept has not returned", async () => {
    let answer: unknown = { outcome: "stayed_on_page", reason: "user_cancelled" };
    phone(() => answer);
    await expect(returnMobileToComputersIfSupported()).resolves.toBe(false);
    answer = { outcome: "somewhere" };
    await expect(returnMobileToComputersIfSupported(), "an answer it cannot read").resolves.toBe(false);
    answer = undefined;
    await expect(returnMobileToComputersIfSupported(), "an app older than the outcome").resolves.toBe(true);
  });
});

describe("other leave commands", () => {
  test.each([
    ["open_new_window", () => openNewWindow()],
    ["create_library_window", () => createNativeLibraryWindow("terminal", null)],
    ["focus_library_window", () => focusNativeLibraryWindow("w-2")],
    ["toggle_launcher_panel", () => toggleLauncherPanel()],
    ["show_computers_for_window", () => showComputersForWindow()],
    ["reconnect_devserver_for_window", () => reconnectDevserverForWindow()],
    ["abandon_devserver_for_window", () => abandonDevserverForWindow()],
  ] as const)("%s resolves when the app keeps the page and tries nothing after it", async (cmd, run) => {
    const invoke = vi.fn(async (_cmd: string) => ({ outcome: "stayed_on_page", reason: "user_cancelled" }));
    phoneShell(invoke);

    await expect(run()).resolves.toBeUndefined();

    expect(invoke.mock.calls.map(([c]) => c)).toEqual([cmd]);
  });
});
