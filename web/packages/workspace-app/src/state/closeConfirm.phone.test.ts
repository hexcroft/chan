// @vitest-environment jsdom
//
// The window's close on the phone apps. A phone app with the close preflight
// owns the close: the page asks it to close and does nothing else first, so
// a close the person then cancels in the app's question, one the app's
// command rejects and one the app goes through with all leave the window's
// session alone: no edit sent ahead, no refusal asked for, no discard, no
// DELETE. What the app's refusal command would have said changes nothing,
// since nobody asks it. While the app has not confirmed the page (its
// registration failed, or its vocabulary could not be read) the close is
// refused with a status line and the app is not asked. Only a phone app
// whose vocabulary was read and lacks the preflight keeps the older order:
// the page discards its session, then asks the app to close.
//
// A fake phone app answers each invoke; the real store's discard runs over a
// recorded transport, so a discard shows as its DELETE.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fakeHost, microtasks, PREFLIGHT_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";
import { json, recordRequests, stopRecordingRequests } from "../__tests__/fetch";
import { fileTab, resetLayout } from "../__tests__/tabs";
import { setClosePreflightStanding } from "../api/desktop";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";
import { flushAndCloseWindow } from "./closeConfirm.svelte";
import { closeView, resetClosePreflightForTests, startClosePreflight } from "./closePreflight.svelte";
import { UNCONFIRMED_SENTENCE } from "./closePreflightQuestion";
import { __testResetSessionDiscarded, __testResetSessionWrites, discardWindowSession } from "./store.svelte";
import { registerPendingEditFlush } from "./tabs.svelte";

const PHONE_COMMANDS = [...PREFLIGHT_COMMANDS, "mobile_back_to_computers", "request_close_window"];
/// A phone app older than the close preflight: its vocabulary reads, and
/// lacks the registration.
const OLDER_PHONE_COMMANDS = ["native_vocabulary", "mobile_back_to_computers", "request_close_window"];

/// What the app's refusal command answers when asked: no refusal, or that
/// the app has no such command.
type Refusal = "answers no refusal" | "is not a command of the app";

let host: FakeHost | null = null;
/// What happened, in order: an edit held or sent, the caller's discard, the
/// session's DELETE, the refusal asked for, the app asked to close.
let events: string[] = [];
let stopEdits: (() => void) | null = null;

beforeEach(() => {
  events = [];
  vi.spyOn(console, "warn").mockImplementation(() => {});
  __testResetSessionDiscarded();
  __testResetSessionWrites();
});

afterEach(() => {
  stopEdits?.();
  stopEdits = null;
  resetClosePreflightForTests();
  // The page's standing with the app outlives the controller.
  setClosePreflightStanding("undeclared");
  host?.remove();
  host = null;
  resetHostVocabularyForTests();
  stopRecordingRequests();
  resetLayout([]);
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  vi.restoreAllMocks();
});

/// One page on a phone app (the single webview's `main` label) that
/// advertises `commands` and answers the refusal command as `refusal` says,
/// with one tab holding an unsaved edit, the controller started and the
/// page's standing read.
async function phone(commands: string[] | null, refusal: Refusal, registers = true): Promise<FakeHost> {
  resetLayout([fileTab({ id: "t1", path: "notes/a.md", content: "unsaved", saved: "saved" })]);
  stopEdits = registerPendingEditFlush("t1", {
    send: () => void events.push("send"),
    hold: () => (events.push("hold"), false),
  });
  recordRequests((request) => {
    if (request.method === "DELETE") events.push(`DELETE ${request.path}`);
    return json({});
  });
  const h = fakeHost({ label: "main", commands });
  h.answer("close_window_refusal", () => {
    events.push("refusal asked");
    if (refusal === "answers no refusal") return null;
    throw new Error("Command close_window_refusal not allowed by ACL");
  });
  h.answer("request_close_window", () => void events.push("app asked to close"));
  if (!registers) {
    h.answer("close_preflight_register", () => {
      throw new Error("the app refused the registration");
    });
  }
  host = h;
  startClosePreflight();
  await microtasks(40);
  events.length = 0;
  return h;
}

/// The close as the close command and the prompt's Close ask for it: with
/// the caller's discard of the window's session.
async function close(): Promise<string | null> {
  const answer = await flushAndCloseWindow({
    discard: () => {
      events.push("discard");
      void discardWindowSession();
    },
  });
  await microtasks(40);
  return answer;
}

const refusals: Refusal[] = ["answers no refusal", "is not a command of the app"];

describe.each(refusals)("a phone app with the close preflight, whose refusal command %s", (refusal) => {
  test("a close the person cancels in the app's question discards nothing and sends nothing first", async () => {
    const h = await phone(PHONE_COMMANDS, refusal);
    h.answer("request_close_window", () => {
      events.push("app asked to close");
      return { outcome: "stayed_on_page", reason: "user_cancelled" };
    });

    expect({ answer: await close(), events, status: closeView.status }).toEqual({
      answer: null,
      events: ["app asked to close"],
      status: null,
    });
  });

  test("a close the app's command rejects discards nothing and says why", async () => {
    const h = await phone(PHONE_COMMANDS, refusal);
    h.answer("request_close_window", () => {
      events.push("app asked to close");
      throw new Error("the app could not close the window");
    });

    expect({ answer: await close(), events, status: closeView.status }).toEqual({
      answer: null,
      events: ["app asked to close"],
      status: "close kept: the app could not close the window",
    });
  });

  test("a close the app goes through with leaves the window's record to the app", async () => {
    await phone(PHONE_COMMANDS, refusal);

    expect({ answer: await close(), events }).toEqual({ answer: null, events: ["app asked to close"] });
  });

  test("while the app's registration fails, the close is refused: the app is not asked and nothing is discarded", async () => {
    await phone(PHONE_COMMANDS, refusal, false);

    expect({ answer: await close(), events, status: closeView.status }).toEqual({
      answer: null,
      events: [],
      status: UNCONFIRMED_SENTENCE,
    });
  });

  test("while the app's vocabulary cannot be read, the close is refused the same way", async () => {
    await phone(null, refusal);

    expect({ answer: await close(), events, status: closeView.status }).toEqual({
      answer: null,
      events: [],
      status: UNCONFIRMED_SENTENCE,
    });
  });
});

describe("a phone app older than the close preflight", () => {
  test("keeps the older order: the page discards its session, then asks the app to close", async () => {
    await phone(OLDER_PHONE_COMMANDS, "answers no refusal");
    await close();

    expect(events.filter((e) => e !== "hold" && e !== "send")).toEqual([
      "refusal asked",
      "discard",
      "DELETE /api/session",
      "app asked to close",
    ]);
  });
});
