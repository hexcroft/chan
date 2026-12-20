import { afterEach, describe, expect, test, vi } from "vitest";

import {
  closePreflightSupport,
  hostRunsTransfer,
  hostSavesPageBytes,
  hostVocabulary,
  isAclRefusal,
  readClosePreflightSupport,
  resetHostVocabularyForTests,
} from "./nativeVocabulary";

type W = Window & typeof globalThis & { __TAURI_INTERNALS__?: unknown };

function asDesktop(invoke: (cmd: string, args?: unknown) => Promise<unknown>): void {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: { invoke },
    configurable: true,
  });
}

afterEach(() => {
  delete (window as W).__TAURI_INTERNALS__;
  vi.restoreAllMocks();
  resetHostVocabularyForTests();
});

describe("isAclRefusal", () => {
  test("recognises every Tauri rejection form for the named command", () => {
    expect(isAclRefusal("create_library_window", "Command create_library_window not allowed by ACL")).toBe(true);
    expect(isAclRefusal("create_library_window", "create_library_window not allowed. Command not found")).toBe(true);
    expect(
      isAclRefusal(
        "create_library_window",
        "create_library_window explicitly denied on origin https://a--b.c.proxy.example",
      ),
    ).toBe(true);
  });

  test("needs both the command name and the refusal wording", () => {
    // A handler's own failure can carry either half; only both mean the ACL
    // rejected the invoke before the handler ran.
    expect(isAclRefusal("create_library_window", "create_library_window timed out")).toBe(false);
    expect(isAclRefusal("create_library_window", 'picked file name is not allowed: ".."')).toBe(false);
  });
});

describe("hostVocabulary", () => {
  test("is null outside a Tauri webview", async () => {
    expect(await hostVocabulary()).toBeNull();
  });

  test("returns the advertised commands as a set", async () => {
    asDesktop(async () => ({
      version: "0.86.0",
      build: "0123abcd4567",
      commands: ["create_library_window", "focus_library_window"],
    }));

    const vocabulary = await hostVocabulary();

    expect(vocabulary?.has("create_library_window")).toBe(true);
    expect(vocabulary?.has("read_dropped_paths")).toBe(false);
  });

  test("an app that cannot answer, or answers garbage, yields null", async () => {
    // An app old enough to lack a command is also old enough to lack this
    // query, so null means "interpret the refusal", never "nothing granted".
    asDesktop(async () => {
      throw new Error("Command native_vocabulary not allowed by ACL");
    });
    expect(await hostVocabulary()).toBeNull();

    asDesktop(async () => null);
    expect(await hostVocabulary()).toBeNull();

    asDesktop(async () => ({ version: "0.86.0", build: "x", commands: "nope" }));
    expect(await hostVocabulary()).toBeNull();
  });
});

// An app with the close preflight stops trusting a page whose vocabulary read
// omits the declaration after the page declared, so no read may omit it.
describe("every vocabulary read declares the close preflight", () => {
  test("the first read and each retry after a failure", async () => {
    let answers = 0;
    const invoke = vi.fn(async () => {
      answers += 1;
      if (answers === 1) throw new Error("not yet granted");
      return { version: "0.140.0", build: "x", commands: ["close_preflight_register"] };
    });
    asDesktop(invoke);

    expect(await hostVocabulary()).toBeNull();
    expect(await hostVocabulary()).not.toBeNull();
    expect(await hostVocabulary(), "a read that succeeded is kept").not.toBeNull();

    expect(invoke.mock.calls).toEqual([
      ["native_vocabulary", { preflightProtocol: 1 }],
      ["native_vocabulary", { preflightProtocol: 1 }],
    ]);
  });
});

// Only a vocabulary that was read and lacks the registration lets a page take
// an older app's path; one that could not be read assumes neither app.
describe("closePreflightSupport", () => {
  test("a read vocabulary with the registration supports the preflight, one without it is legacy", async () => {
    asDesktop(async () => ({ version: "0.140.0", build: "x", commands: ["close_preflight_register", "reload_window"] }));
    expect(await readClosePreflightSupport()).toBe("supported");
    expect(closePreflightSupport()).toBe("supported");

    resetHostVocabularyForTests();
    asDesktop(async () => ({ version: "0.139.0", build: "x", commands: ["reload_window", "mobile_back_to_computers"] }));
    expect(await readClosePreflightSupport()).toBe("legacy");
    expect(closePreflightSupport()).toBe("legacy");
  });

  test("a browser has no app to ask, whatever vocabulary it is handed", async () => {
    expect(closePreflightSupport()).toBe("none");
    expect(closePreflightSupport(new Set(["reload_window"])), "a vocabulary without the registration").toBe("none");
    expect(await readClosePreflightSupport()).toBe("none");
  });

  test("an app whose vocabulary was not read, was refused or is unreadable is unknown", async () => {
    asDesktop(async () => {
      throw new Error("Command native_vocabulary not allowed by ACL");
    });
    expect(closePreflightSupport(), "nothing read yet").toBe("unknown");
    expect(closePreflightSupport(null)).toBe("unknown");
    expect(await readClosePreflightSupport()).toBe("unknown");

    asDesktop(async () => ({ version: "0.140.0", build: "x", commands: "close_preflight_register" }));
    expect(await readClosePreflightSupport()).toBe("unknown");
    expect(closePreflightSupport()).toBe("unknown");
  });
});

describe("hostRunsTransfer", () => {
  const IPHONE = "Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
  const ANDROID = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Mobile Safari/537.36 wv";

  function onPhone(agent: string): void {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(agent);
  }

  test("a browser runs no native transfer", () => {
    expect(hostRunsTransfer("download_file_native")).toBe(false);
    expect(hostRunsTransfer("upload_files_native")).toBe(false);
  });

  test("before the vocabulary is read, the desktop runs both and a phone app neither", () => {
    asDesktop(async () => {
      throw new Error("unread");
    });
    expect(hostRunsTransfer("download_file_native")).toBe(true);
    expect(hostRunsTransfer("upload_files_native")).toBe(true);

    for (const agent of [IPHONE, ANDROID]) {
      vi.restoreAllMocks();
      onPhone(agent);
      expect(hostRunsTransfer("download_file_native"), agent).toBe(false);
      expect(hostRunsTransfer("upload_files_native"), agent).toBe(false);
      expect(hostRunsTransfer("begin_generated_download"), agent).toBe(false);
    }
  });

  test("a desktop whose vocabulary cannot be read keeps its native transfers", async () => {
    // An app older than the query refuses it; the refusal is not cached as
    // a vocabulary, so the desktop's rule still holds after the read.
    asDesktop(async () => {
      throw new Error("Command native_vocabulary not allowed by ACL");
    });
    expect(await hostVocabulary()).toBeNull();

    expect(hostRunsTransfer("download_file_native")).toBe(true);
    expect(hostRunsTransfer("upload_files_native")).toBe(true);
    expect(hostRunsTransfer("begin_generated_download")).toBe(true);
  });

  test("once read, the vocabulary decides on any host", async () => {
    // The phone apps advertise their vocabulary without the desktop's
    // transfer commands, so a phone that ever gains one is taken at its word,
    // and an app whose vocabulary lacks one is not asked for it.
    onPhone(IPHONE);
    asDesktop(async () => ({ version: "0.138.0", build: "x", commands: ["download_file_native"] }));
    await hostVocabulary();
    expect(hostRunsTransfer("download_file_native")).toBe(true);
    expect(hostRunsTransfer("upload_files_native")).toBe(false);

    vi.restoreAllMocks();
    resetHostVocabularyForTests();
    asDesktop(async () => ({ version: "0.138.0", build: "x", commands: ["reload_window"] }));
    await hostVocabulary();
    expect(hostRunsTransfer("download_file_native")).toBe(false);
    expect(hostRunsTransfer("upload_files_native")).toBe(false);
  });
});

describe("hostSavesPageBytes", () => {
  const IPHONE = "Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
  const ANDROID = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Mobile Safari/537.36 wv";

  test("only the Android app cannot save bytes the page made", () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(ANDROID);
    expect(hostSavesPageBytes(), "Android's browser").toBe(true);

    asDesktop(async () => null);
    expect(hostSavesPageBytes(), "the Android app").toBe(false);

    vi.restoreAllMocks();
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE);
    expect(hostSavesPageBytes(), "the iOS app").toBe(true);

    vi.restoreAllMocks();
    expect(hostSavesPageBytes(), "chan-desktop").toBe(true);
  });
});
