// @vitest-environment jsdom
//
// The page's half of the close preflight wire: what each call sends, with
// optional fields left out and the contract's nulls and empty lists spelled
// out, and how each answer and each host event is read. A host request or
// answer of the wrong shape is never read as one that said something.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  CLOSE_PREFLIGHT_EVENT,
  CLOSE_PREFLIGHT_FINALIZE_EVENT,
  ackClosePreflight,
  answerNativeWindowClose,
  closeDecisionJoined,
  closePreflightStanding,
  hasTauriEventBridge,
  hideWindowFromCloseConfirm,
  listenTauriEventStrict,
  onTauriEvent,
  parseClosePreflightFinalize,
  parseClosePreflightRequest,
  prepareNativeWindowClose,
  registerClosePreflight,
  replyClosePreflightFinalized,
  reportClosePreflight,
  requestTmuxDetach,
  setClosePreflightStanding,
} from "./desktop";
import { listenForTransportReplacement, resetMobileRecoveryForTests } from "./mobileRecovery";
import { resetHostVocabularyForTests } from "./nativeVocabulary";

type Invoke = (cmd: string, args?: unknown) => Promise<unknown>;
type W = Window & typeof globalThis & { __TAURI__?: unknown; __TAURI_INTERNALS__?: unknown };

function desktopWindow(invoke: Invoke, label = "lib-0a1b2c3d::w-1"): void {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: { invoke, metadata: { currentWindow: { label }, currentWebview: { label } } },
    configurable: true,
  });
}

/// A desktop whose vocabulary offers the close decision, answering
/// `respond` for every other command.
function decisionHost(respond: (cmd: string, args?: unknown) => unknown) {
  const invoke = vi.fn(async (cmd: string, args?: unknown) => {
    if (cmd === "native_vocabulary") return { version: "0.140.0", build: "t", commands: ["prepare_window_close"] };
    return respond(cmd, args);
  });
  desktopWindow(invoke);
  return invoke;
}

function sent(invoke: ReturnType<typeof vi.fn>, cmd: string): unknown[] {
  return invoke.mock.calls.filter(([c]) => c === cmd).map(([, args]) => args);
}

beforeEach(() => {
  resetHostVocabularyForTests();
});

afterEach(() => {
  delete (window as W).__TAURI__;
  delete (window as W).__TAURI_INTERNALS__;
  resetHostVocabularyForTests();
  vi.restoreAllMocks();
});

const TOKEN = {
  tabId: "t-1",
  tabLifetimeId: "life-1",
  localEditRevision: 4,
  needsCopy: true,
  copyId: "copy-1",
  storageKey: "chan.copy.k1",
  revision: 2,
};

// Registration records the page's standing, which every case here starts
// from undeclared.
describe("registration", () => {
  test("names the document, the protocol and the listener, and leaves out an unacknowledged generation", async () => {
    setClosePreflightStanding("undeclared");
    const invoke = vi.fn(async () => ({ replacementGeneration: 0, latestReadySequence: null }));
    desktopWindow(invoke);

    await expect(registerClosePreflight({ documentId: "doc-1", recoveryListenerReady: false })).resolves.toEqual({
      replacementGeneration: 0,
      latestReadySequence: null,
    });
    await registerClosePreflight({ documentId: "doc-1", recoveryListenerReady: true, acknowledgedReplacementGeneration: 0 });
    await registerClosePreflight({ documentId: "doc-1", recoveryListenerReady: true, acknowledgedReplacementGeneration: null });

    expect(invoke.mock.calls).toEqual([
      ["close_preflight_register", { documentId: "doc-1", protocolVersion: 1, recoveryListenerReady: false }],
      [
        "close_preflight_register",
        { documentId: "doc-1", protocolVersion: 1, recoveryListenerReady: true, acknowledgedReplacementGeneration: 0 },
      ],
      ["close_preflight_register", { documentId: "doc-1", protocolVersion: 1, recoveryListenerReady: true }],
    ]);
  });

  test("reads a null or absent generation as none and keeps the ready sequence", async () => {
    setClosePreflightStanding("undeclared");
    desktopWindow(async () => ({ replacementGeneration: null, latestReadySequence: 7 }));
    await expect(registerClosePreflight({ documentId: "d", recoveryListenerReady: true })).resolves.toEqual({
      replacementGeneration: null,
      latestReadySequence: 7,
    });
    desktopWindow(async () => ({ latestReadySequence: 2 }));
    await expect(registerClosePreflight({ documentId: "d", recoveryListenerReady: true })).resolves.toEqual({
      replacementGeneration: null,
      latestReadySequence: 2,
    });
  });

  test("an accepted registration makes the page registered, and a later refusal does not undo it", async () => {
    setClosePreflightStanding("undeclared");
    let refuse = true;
    desktopWindow(async () => {
      if (refuse) throw "registration refused";
      return { replacementGeneration: 1, latestReadySequence: null };
    });

    await expect(registerClosePreflight({ documentId: "d", recoveryListenerReady: true })).rejects.toThrow(
      "registration refused",
    );
    expect(closePreflightStanding(), "a first refusal leaves the host's view unknown").toBe("indeterminate");

    refuse = false;
    await registerClosePreflight({ documentId: "d", recoveryListenerReady: true });
    expect(closePreflightStanding()).toBe("registered");

    refuse = true;
    await expect(registerClosePreflight({ documentId: "d", recoveryListenerReady: true })).rejects.toThrow();
    expect(closePreflightStanding()).toBe("registered");
  });

  test.each([
    ["nothing", undefined],
    ["a generation that is not a count", { replacementGeneration: -1, latestReadySequence: null }],
    ["a sequence that is not a count", { replacementGeneration: 0, latestReadySequence: "3" }],
  ])("an answer of %s rejects and leaves the standing unknown", async (_name, answer) => {
    setClosePreflightStanding("undeclared");
    desktopWindow(async () => answer);
    await expect(registerClosePreflight({ documentId: "d", recoveryListenerReady: true })).rejects.toThrow(
      "unreadable registration",
    );
    expect(closePreflightStanding()).toBe("indeterminate");
  });
});

describe("acknowledgement and report", () => {
  test("an acknowledgement names the request and this page's own document", async () => {
    const invoke = vi.fn(async () => undefined);
    desktopWindow(invoke);
    await ackClosePreflight({ requestId: "r-1", documentId: "doc-1" });
    expect(invoke.mock.calls).toEqual([["close_preflight_ack", { requestId: "r-1", documentId: "doc-1" }]]);
  });

  test("a report always carries its three lists and an explicit decision, and each token its copy fields", async () => {
    const invoke = vi.fn(async () => undefined);
    desktopWindow(invoke);

    await reportClosePreflight({
      requestId: "r-1",
      documentId: "doc-1",
      phase: "asking",
      windowTitle: "notes",
      unconfirmedCount: 1,
      allCopiesStored: false,
      documentEditRevision: 9,
      tabs: [{ tabId: "t-2", tabLifetimeId: "life-2", localEditRevision: 1, needsCopy: false }],
    });

    expect(invoke.mock.calls).toEqual([
      [
        "close_preflight_report",
        {
          report: {
            requestId: "r-1",
            documentId: "doc-1",
            phase: "asking",
            windowTitle: "notes",
            unconfirmedCount: 1,
            allCopiesStored: false,
            documentEditRevision: 9,
            copyFailureReasons: [],
            tabNames: [],
            tabs: [
              {
                tabId: "t-2",
                tabLifetimeId: "life-2",
                localEditRevision: 1,
                copyId: null,
                storageKey: null,
                revision: 0,
                needsCopy: false,
              },
            ],
            decision: null,
          },
        },
      ],
    ]);
  });

  test("a report sends its decision and nothing it was not built from", async () => {
    const invoke = vi.fn(async () => undefined);
    desktopWindow(invoke);
    const report = {
      requestId: "r-1",
      documentId: "doc-1",
      phase: "done" as const,
      windowTitle: "notes",
      unconfirmedCount: 1,
      allCopiesStored: true,
      documentEditRevision: 9,
      copyFailureReasons: ["quota"],
      tabNames: ["a.md"],
      tabs: [{ ...TOKEN, label: "a.md" }],
      decision: "keep_on_device" as const,
      consent: { held: true },
    };

    await reportClosePreflight(report);

    const [{ report: wire }] = sent(invoke, "close_preflight_report") as [{ report: Record<string, unknown> }];
    expect(Object.keys(wire).sort()).toEqual(
      [
        "allCopiesStored",
        "copyFailureReasons",
        "decision",
        "documentEditRevision",
        "documentId",
        "phase",
        "requestId",
        "tabNames",
        "tabs",
        "unconfirmedCount",
        "windowTitle",
      ].sort(),
    );
    expect(wire.decision).toBe("keep_on_device");
    expect(wire.tabs).toEqual([TOKEN]);
  });

  test("a refused report rejects", async () => {
    desktopWindow(async () => {
      throw "invalid report";
    });
    await expect(
      reportClosePreflight({
        requestId: "r",
        documentId: "d",
        phase: "done",
        windowTitle: "",
        unconfirmedCount: 0,
        allCopiesStored: true,
        documentEditRevision: 0,
        decision: "clean",
      }),
    ).rejects.toBe("invalid report");
  });
});

describe("finalize replies", () => {
  test("a reply spells out its defaults, and its targets carry no needsCopy and explicit nulls", async () => {
    const invoke = vi.fn(async () => undefined);
    desktopWindow(invoke);

    await replyClosePreflightFinalized({ operationId: "op-1", requestId: "f-1", documentId: "doc-1", status: "stale" });
    await replyClosePreflightFinalized({
      operationId: "op-1",
      requestId: "f-2",
      documentId: "doc-1",
      status: "newly_protected",
      shortLeaseDisarmed: true,
      verifiedTargets: [TOKEN, { tabId: "t-3", tabLifetimeId: "life-3", localEditRevision: 0 }],
      updatedReport: {
        requestId: "r-1",
        documentId: "doc-1",
        phase: "done",
        windowTitle: "notes",
        unconfirmedCount: 1,
        allCopiesStored: true,
        documentEditRevision: 9,
      },
      reasons: ["error"],
    });

    expect(sent(invoke, "close_preflight_finalized")).toEqual([
      {
        reply: {
          operationId: "op-1",
          requestId: "f-1",
          documentId: "doc-1",
          status: "stale",
          shortLeaseDisarmed: false,
          verifiedTargets: [],
          updatedReport: null,
          reasons: [],
        },
      },
      {
        reply: {
          operationId: "op-1",
          requestId: "f-2",
          documentId: "doc-1",
          status: "newly_protected",
          shortLeaseDisarmed: true,
          verifiedTargets: [
            { tabId: "t-1", tabLifetimeId: "life-1", localEditRevision: 4, copyId: "copy-1", storageKey: "chan.copy.k1", revision: 2 },
            { tabId: "t-3", tabLifetimeId: "life-3", localEditRevision: 0, copyId: null, storageKey: null, revision: 0 },
          ],
          updatedReport: {
            requestId: "r-1",
            documentId: "doc-1",
            phase: "done",
            windowTitle: "notes",
            unconfirmedCount: 1,
            allCopiesStored: true,
            documentEditRevision: 9,
            copyFailureReasons: [],
            tabNames: [],
            tabs: [],
            decision: null,
          },
          reasons: ["error"],
        },
      },
    ]);
  });
});

describe("tmux detach", () => {
  test("names the terminal session and reads each outcome", async () => {
    let outcome: unknown = { outcome: "detached" };
    const invoke = vi.fn(async () => outcome);
    desktopWindow(invoke);

    await expect(requestTmuxDetach({ terminalSessionId: "s-1" })).resolves.toEqual({ outcome: "detached" });
    outcome = { outcome: "cancelled" };
    await expect(requestTmuxDetach({ terminalSessionId: "s-1" })).resolves.toEqual({ outcome: "cancelled" });
    expect(invoke.mock.calls[0]).toEqual(["request_tmux_detach", { terminalSessionId: "s-1" }]);
  });

  test("rejects on the desktop's error and on an answer that says neither", async () => {
    desktopWindow(async () => {
      throw "another detach holds the connection";
    });
    await expect(requestTmuxDetach({ terminalSessionId: "s-1" })).rejects.toBe("another detach holds the connection");
    for (const answer of [undefined, { outcome: "gone" }, "detached"]) {
      desktopWindow(async () => answer);
      await expect(requestTmuxDetach({ terminalSessionId: "s-1" }), String(answer)).rejects.toThrow(
        "unreadable tmux detach outcome",
      );
    }
  });
});

describe("host events", () => {
  test("are the window events the hosts dispatch", () => {
    expect([CLOSE_PREFLIGHT_EVENT, CLOSE_PREFLIGHT_FINALIZE_EVENT]).toEqual([
      "chan:close-preflight",
      "chan:close-preflight-finalize",
    ]);
  });

  const REQUEST = {
    requestId: "r-1",
    documentId: "doc-1",
    action: "restart_update",
    mode: "report_only",
    drainMs: 2000,
    activeTransfer: "local",
  };

  test("a request reads whole, including one that names no document", () => {
    expect(parseClosePreflightRequest(REQUEST)).toEqual(REQUEST);
    expect(parseClosePreflightRequest({ ...REQUEST, documentId: null })).toEqual({ ...REQUEST, documentId: null });
  });

  test.each([
    ["no object", "r-1"],
    ["no request id", { ...REQUEST, requestId: "" }],
    ["a document id that is no string", { ...REQUEST, documentId: 3 }],
    ["no document id", { ...REQUEST, documentId: undefined }],
    ["an unknown action", { ...REQUEST, action: "minimize" }],
    ["an unknown mode", { ...REQUEST, mode: "silent" }],
    ["a drain that is not a count", { ...REQUEST, drainMs: -1 }],
    ["an unknown transfer", { ...REQUEST, activeTransfer: "both" }],
  ])("a request with %s is not read", (_name, detail) => {
    expect(parseClosePreflightRequest(detail)).toBeNull();
  });

  const FREEZE = {
    operationId: "op-1",
    requestId: "f-1",
    documentId: "doc-1",
    action: "freeze_and_verify",
    reportRequestId: "r-1",
    intent: "discard",
    disarmShortLease: false,
    leaseMs: 6000,
    deadHostBackstopMs: 180000,
    expectedDocumentEditRevision: 9,
    expectedProtectedTabLifetimeIds: ["life-1"],
    targets: [TOKEN],
  };

  test("a freeze reads with the report it answers, its targets without needsCopy", () => {
    const { needsCopy: _dropped, ...target } = TOKEN;
    expect(parseClosePreflightFinalize(FREEZE)).toEqual({ ...FREEZE, targets: [target] });
  });

  test("a freeze that names no report still reads, without one", () => {
    const { reportRequestId: _absent, ...freeze } = FREEZE;
    expect(parseClosePreflightFinalize(freeze)).toEqual(expect.not.objectContaining({ reportRequestId: expect.anything() }));
    expect(parseClosePreflightFinalize(freeze)?.action).toBe("freeze_and_verify");
  });

  test("a target's absent copy fields read as null, null and 0", () => {
    const step = parseClosePreflightFinalize({
      ...FREEZE,
      targets: [{ tabId: "t-1", tabLifetimeId: "life-1", localEditRevision: 1 }],
    });
    expect(step).toMatchObject({
      targets: [{ tabId: "t-1", tabLifetimeId: "life-1", localEditRevision: 1, copyId: null, storageKey: null, revision: 0 }],
    });
  });

  test.each([
    ["commit_discard", { disarmShortLease: true, deadHostBackstopMs: 180000, expectedDocumentEditRevision: 9, targets: [] }],
    ["renew_lease", { leaseMs: 6000 }],
    ["commit_point", { deadHostBackstopMs: 180000 }],
    ["resume", {}],
    ["resume_and_restore", {}],
  ])("%s reads only the fields it carries, never a report id", (action, fields) => {
    const step = parseClosePreflightFinalize({
      operationId: "op-1",
      requestId: "f-2",
      documentId: "doc-1",
      action,
      reportRequestId: "r-1",
      intent: "discard",
      leaseMs: 6000,
      deadHostBackstopMs: 180000,
      targets: [],
      ...fields,
    });
    expect(step).toEqual({ operationId: "op-1", requestId: "f-2", documentId: "doc-1", action, ...fields });
  });

  const STEPS: Record<string, Record<string, unknown>> = {
    freeze_and_verify: FREEZE,
    commit_discard: {
      operationId: "op-1",
      requestId: "f-2",
      documentId: "doc-1",
      action: "commit_discard",
      disarmShortLease: true,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: 9,
      targets: [TOKEN],
    },
    renew_lease: { operationId: "op-1", requestId: "f-3", documentId: "doc-1", action: "renew_lease", leaseMs: 6000 },
    commit_point: {
      operationId: "op-1",
      requestId: "f-4",
      documentId: "doc-1",
      action: "commit_point",
      deadHostBackstopMs: 180000,
    },
  };
  const CARRIED = Object.entries(STEPS).flatMap(([action, step]) =>
    Object.keys(step)
      .filter((field) => !["operationId", "requestId", "documentId", "action", "reportRequestId"].includes(field))
      .map((field) => [action, field] as const),
  );

  test.each(CARRIED)("a %s step without its %s is not read", (action, field) => {
    const { [field]: _missing, ...step } = STEPS[action]!;
    expect(parseClosePreflightFinalize(STEPS[action])).not.toBeNull();
    expect(parseClosePreflightFinalize(step)).toBeNull();
  });

  test("a discard with no targets is read with none only when it says so", () => {
    expect(parseClosePreflightFinalize({ ...STEPS.commit_discard, targets: [] })).toMatchObject({ targets: [] });
    const { targets: _missing, ...step } = STEPS.commit_discard!;
    expect(parseClosePreflightFinalize(step)).toBeNull();
  });

  test.each([
    ["no object", null],
    ["no operation id", { ...FREEZE, operationId: "" }],
    ["no request id", { ...FREEZE, requestId: undefined }],
    ["a document id that is no string", { ...FREEZE, documentId: null }],
    ["an unknown action", { ...FREEZE, action: "commit" }],
    ["an inherited name for an action", { ...FREEZE, action: "toString" }],
    ["an unknown intent", { ...FREEZE, intent: "keep" }],
    ["a lease that is not a count", { ...FREEZE, leaseMs: "6000" }],
    ["a revision that is not a count", { ...FREEZE, expectedDocumentEditRevision: 1.5 }],
    ["protected ids that are not strings", { ...FREEZE, expectedProtectedTabLifetimeIds: [1] }],
    ["a target without its lifetime", { ...FREEZE, targets: [{ tabId: "t", localEditRevision: 0 }] }],
    ["a target whose copy id is no string", { ...FREEZE, targets: [{ ...TOKEN, copyId: 4 }] }],
    ["a report id that is empty", { ...FREEZE, reportRequestId: "" }],
  ])("a finalize step with %s is not read", (_name, detail) => {
    let parsed: unknown = undefined;
    expect(() => (parsed = parseClosePreflightFinalize(detail))).not.toThrow();
    expect(parsed).toBeNull();
  });
});

describe("the close decision", () => {
  test("states the occupancy, the terminal exit and a revision when it has one", async () => {
    const invoke = decisionHost(() => null);
    await prepareNativeWindowClose({ occupancy: "occ", terminalExit: true, documentEditRevision: 3 });
    await prepareNativeWindowClose({ occupancy: "occ", terminalExit: false });
    await prepareNativeWindowClose("occ");
    expect(sent(invoke, "prepare_window_close")).toEqual([
      { occupancy: "occ", terminalExit: true, documentEditRevision: 3 },
      { occupancy: "occ", terminalExit: false },
      { occupancy: "occ", terminalExit: false },
    ]);
  });

  test("reads whether the desktop stated where a Close goes and what a Hide does", async () => {
    const base = { id: "d-1", last_shown: true, other_sessions: 2, terminal_exit: false };
    let answer: unknown = { ...base, close_redirects_to_host: false, hide_consequence: "departing" };
    decisionHost(() => answer);

    const joined = await prepareNativeWindowClose({ occupancy: "occ", terminalExit: false });
    expect(joined).toEqual({ ...base, close_redirects_to_host: false, hide_consequence: "departing" });
    expect(closeDecisionJoined(joined!)).toBe(true);

    answer = base;
    const older = await prepareNativeWindowClose({ occupancy: "occ", terminalExit: false });
    expect(older).toEqual(base);
    expect(closeDecisionJoined(older!)).toBe(false);
  });

  test("drops a consequence it cannot read, so the decision reads as from a desktop without the preflight", async () => {
    decisionHost(() => ({
      id: "d-1",
      last_shown: false,
      other_sessions: 0,
      terminal_exit: false,
      close_redirects_to_host: true,
      hide_consequence: "vanish",
    }));
    const decision = await prepareNativeWindowClose({ occupancy: "occ", terminalExit: false });
    expect(decision).not.toHaveProperty("hide_consequence");
    expect(closeDecisionJoined(decision!)).toBe(false);
  });

  test.each([
    ["a consequence but no redirect", { hide_consequence: "hidden_live" }],
    ["a redirect but no consequence", { close_redirects_to_host: false }],
  ])("a decision with %s is from a desktop without the preflight", async (_name, fields) => {
    decisionHost(() => ({ id: "d-1", last_shown: false, other_sessions: 0, terminal_exit: false, ...fields }));
    const decision = await prepareNativeWindowClose({ occupancy: "occ", terminalExit: false });
    expect(decision).toMatchObject(fields);
    expect(closeDecisionJoined(decision!)).toBe(false);
  });

  test("no decision reads as none", async () => {
    decisionHost(() => null);
    await expect(prepareNativeWindowClose({ occupancy: "occ", terminalExit: false })).resolves.toBeNull();
  });

  const WHOLE = { id: "d-1", last_shown: true, other_sessions: 1, terminal_exit: false };

  test.each([
    ["no id", { ...WHOLE, id: undefined }],
    ["an empty id", { ...WHOLE, id: "" }],
    ["no last-shown reading", { ...WHOLE, last_shown: undefined }],
    ["a last-shown reading that is no boolean", { ...WHOLE, last_shown: "yes" }],
    ["no session count", { ...WHOLE, other_sessions: undefined }],
    ["a session count that is not a count", { ...WHOLE, other_sessions: -1 }],
    ["no terminal exit", { ...WHOLE, terminal_exit: undefined }],
    ["no object", "d-1"],
  ])("a decision with %s rejects rather than read a default", async (_name, answer) => {
    decisionHost(() => answer);
    await expect(prepareNativeWindowClose({ occupancy: "occ", terminalExit: false })).rejects.toThrow(
      "unreadable close decision",
    );
  });

  test("an answer states the decision it answers and its optional parts only when given", async () => {
    const invoke = decisionHost(() => "closed");
    const finalize = {
      documentId: "doc-1",
      intent: "discard" as const,
      expectedDocumentEditRevision: 9,
      expectedProtectedTabLifetimeIds: ["life-1"],
      targets: [TOKEN, { tabId: "t-3", tabLifetimeId: "life-3", localEditRevision: 0 }],
    };

    await answerNativeWindowClose({ decision: "d-1", occupancy: "occ", close: true });
    await answerNativeWindowClose({
      decision: "d-1",
      occupancy: "occ",
      close: true,
      moved: { session: null },
      documentEditRevision: 9,
      finalize,
    });
    await answerNativeWindowClose("d-1", "occ", false);

    expect(sent(invoke, "answer_window_close")).toEqual([
      { decision: "d-1", occupancy: "occ", close: true },
      {
        decision: "d-1",
        occupancy: "occ",
        close: true,
        moved: { session: null },
        documentEditRevision: 9,
        finalize: {
          documentId: "doc-1",
          intent: "discard",
          expectedDocumentEditRevision: 9,
          expectedProtectedTabLifetimeIds: ["life-1"],
          targets: [
            { tabId: "t-1", tabLifetimeId: "life-1", localEditRevision: 4, copyId: "copy-1", storageKey: "chan.copy.k1", revision: 2 },
            { tabId: "t-3", tabLifetimeId: "life-3", localEditRevision: 0, copyId: null, storageKey: null, revision: 0 },
          ],
        },
      },
      { decision: "d-1", occupancy: "occ", close: false, moved: null },
    ]);
  });

  test("reads each answer, and rejects one it cannot read to a close without finalize as it rejects the desktop's error", async () => {
    let answer: unknown;
    let error: unknown = null;
    decisionHost(() => {
      if (error !== null) throw error;
      return answer;
    });
    for (const known of ["closed", "kept", "stale", "indeterminate"]) {
      answer = known;
      await expect(answerNativeWindowClose({ decision: "d", occupancy: "o", close: true })).resolves.toBe(known);
    }
    for (const unknown of [undefined, null, "gone", { answer: "closed" }]) {
      answer = unknown;
      await expect(answerNativeWindowClose({ decision: "d", occupancy: "o", close: true }), String(unknown)).rejects.toThrow(
        "unreadable close answer",
      );
    }
    answer = "departed";
    await expect(answerNativeWindowClose("d", "o", true), "the older positional form").rejects.toThrow(
      "unreadable close answer",
    );
    error = "window claim held by another close";
    await expect(answerNativeWindowClose({ decision: "d", occupancy: "o", close: true })).rejects.toBe(
      "window claim held by another close",
    );
  });

  // Once the desktop holds an agreed close it may commit it against the page,
  // so an answer that says nothing readable leaves the outcome unknown.
  test("an answer it cannot read to a close that carried finalize reads as indeterminate; the desktop's error still rejects", async () => {
    let answer: unknown;
    let error: unknown = null;
    decisionHost(() => {
      if (error !== null) throw error;
      return answer;
    });
    const agreed = {
      decision: "d",
      occupancy: "o",
      close: true,
      finalize: {
        documentId: "doc-1",
        intent: "keep_on_device" as const,
        expectedDocumentEditRevision: 1,
        expectedProtectedTabLifetimeIds: [],
        targets: [],
      },
    };
    for (const unknown of [undefined, null, "gone", { answer: "closed" }]) {
      answer = unknown;
      await expect(answerNativeWindowClose(agreed), String(unknown)).resolves.toBe("indeterminate");
    }
    answer = "kept";
    await expect(answerNativeWindowClose(agreed)).resolves.toBe("kept");
    error = "window claim held by another close";
    await expect(answerNativeWindowClose(agreed)).rejects.toBe("window claim held by another close");
  });
});

describe("Hide with a decision", () => {
  test("states only what it was given", async () => {
    const invoke = decisionHost(() => "hidden_live");
    await hideWindowFromCloseConfirm({});
    await hideWindowFromCloseConfirm({
      decision: "d-1",
      occupancy: "occ",
      documentEditRevision: 2,
      expectedConsequence: "departing",
      finalize: {
        documentId: "doc-1",
        intent: "keep_on_device",
        expectedDocumentEditRevision: 2,
        expectedProtectedTabLifetimeIds: [],
        targets: [{ tabId: "t-1", tabLifetimeId: "life-1", localEditRevision: 1 }],
      },
    });
    expect(sent(invoke, "hide_window_from_close_confirm")).toEqual([
      {},
      {
        decision: "d-1",
        occupancy: "occ",
        documentEditRevision: 2,
        expectedConsequence: "departing",
        finalize: {
          documentId: "doc-1",
          intent: "keep_on_device",
          expectedDocumentEditRevision: 2,
          expectedProtectedTabLifetimeIds: [],
          targets: [{ tabId: "t-1", tabLifetimeId: "life-1", localEditRevision: 1, copyId: null, storageKey: null, revision: 0 }],
        },
      },
    ]);
  });

  test("reads each answer, a refusal as its sentence, and a unit answer as a desktop without the preflight", async () => {
    let answer: unknown;
    let refusal: unknown = null;
    decisionHost(() => {
      if (refusal !== null) throw refusal;
      return answer;
    });
    for (const known of ["kept_open", "hidden_live", "departing", "stale", "cancelled"]) {
      answer = known;
      await expect(hideWindowFromCloseConfirm({ decision: "d" })).resolves.toEqual({ answer: known });
    }
    for (const unit of [undefined, null]) {
      answer = unit;
      await expect(hideWindowFromCloseConfirm({ decision: "d" }), String(unit)).resolves.toBeNull();
    }
    for (const unreadable of ["buried", { answer: "departing" }, "indeterminate"]) {
      answer = unreadable;
      await expect(hideWindowFromCloseConfirm({ decision: "d" }), String(unreadable)).resolves.toEqual({
        refusal: "chan-desktop answered an unreadable hide answer",
      });
    }
    refusal = "this is chan's last shown window: hiding it would quit chan";
    await expect(hideWindowFromCloseConfirm({ decision: "d" })).resolves.toEqual({
      refusal: "this is chan's last shown window: hiding it would quit chan",
    });
    refusal = new Error("Command hide_window_from_close_confirm not allowed by ACL");
    await expect(hideWindowFromCloseConfirm({})).resolves.toEqual({
      refusal: "Command hide_window_from_close_confirm not allowed by ACL",
    });
  });

  // A burial hands the desktop the page's agreed keep, so an answer that says
  // nothing readable may follow a burial that went ahead. Only a desktop
  // with the close preflight is sent one, and it never answers unit.
  test("an answer it cannot read to a burial reads as indeterminate, a unit answer included; a refusal reads as before", async () => {
    let answer: unknown;
    let refusal: unknown = null;
    decisionHost(() => {
      if (refusal !== null) throw refusal;
      return answer;
    });
    const burial = {
      decision: "d",
      expectedConsequence: "departing" as const,
      finalize: {
        documentId: "doc-1",
        intent: "keep_on_device" as const,
        expectedDocumentEditRevision: 1,
        expectedProtectedTabLifetimeIds: [],
        targets: [],
      },
    };
    for (const unreadable of ["buried", { answer: "departing" }, "indeterminate", null, undefined]) {
      answer = unreadable;
      await expect(hideWindowFromCloseConfirm(burial), String(unreadable)).resolves.toEqual({ answer: "indeterminate" });
    }
    answer = "departing";
    await expect(hideWindowFromCloseConfirm(burial)).resolves.toEqual({ answer: "departing" });
    refusal = "this is chan's last shown window: hiding it would quit chan";
    await expect(hideWindowFromCloseConfirm(burial)).resolves.toEqual({
      refusal: "this is chan's last shown window: hiding it would quit chan",
    });
  });

  test("the overlay's plain Hide still answers null once hidden and the refusal otherwise", async () => {
    let refusal: unknown = null;
    const invoke = decisionHost(() => {
      if (refusal !== null) throw refusal;
      return "departing";
    });
    await expect(hideWindowFromCloseConfirm()).resolves.toBeNull();
    refusal = "this is chan's last shown window";
    await expect(hideWindowFromCloseConfirm()).resolves.toBe("this is chan's last shown window");
    expect(sent(invoke, "hide_window_from_close_confirm")).toEqual([undefined, undefined]);
  });

  test("the overlay's plain Hide reads a cancelled detach as the window staying, as an older desktop's rejection did", async () => {
    let answer: unknown = "cancelled";
    decisionHost(() => answer);
    await expect(hideWindowFromCloseConfirm()).resolves.toBe("cancelled");
    answer = "stale";
    await expect(hideWindowFromCloseConfirm()).resolves.toBe("stale");
    for (const hidden of ["kept_open", "hidden_live", "departing", null, undefined]) {
      answer = hidden;
      await expect(hideWindowFromCloseConfirm(), String(hidden)).resolves.toBeNull();
    }
  });
});

// A listener the page vouches for to the host must really be installed, so
// its subscribe rejects on a refusal; a listener that only follows a display
// setting keeps booting the same everywhere, so its subscribe degrades.
describe("host event listeners", () => {
  function eventBridge(listen: (...args: unknown[]) => unknown): void {
    Object.defineProperty(window, "__TAURI__", { value: { event: { listen } }, configurable: true });
  }

  test("a refused strict listener rejects instead of passing for a live one", async () => {
    eventBridge(() => Promise.reject(new Error("event.listen not allowed")));
    await expect(listenTauriEventStrict("mobile-recovery-state", () => {})).rejects.toThrow("event.listen not allowed");

    eventBridge(() => {
      throw new Error("listen threw");
    });
    await expect(listenTauriEventStrict("mobile-recovery-state", () => {})).rejects.toThrow("listen threw");
  });

  test("an installed strict listener delivers payloads, names its target, and resolves its unlisten", async () => {
    const unlisten = vi.fn();
    const listen = vi.fn((_event: unknown, handler: unknown) => {
      deliver = handler as (e: { payload: unknown }) => void;
      return Promise.resolve(unlisten);
    });
    let deliver: ((e: { payload: unknown }) => void) | null = null;
    eventBridge(listen);
    const heard: unknown[] = [];
    const target = { kind: "WebviewWindow" as const, label: "lib-0a1b::w-1" };
    const off = await listenTauriEventStrict("mobile-recovery-state", (payload) => heard.push(payload), target);
    deliver!({ payload: { phase: "ready" } });
    off();
    expect(heard).toEqual([{ phase: "ready" }]);
    expect(unlisten).toHaveBeenCalledTimes(1);
    expect(listen).toHaveBeenCalledWith("mobile-recovery-state", expect.any(Function), { target });
  });

  test("a page with no event bridge installs nothing and says so", async () => {
    await expect(listenTauriEventStrict("mobile-recovery-state", () => {})).resolves.toBeTypeOf("function");
    expect(hasTauriEventBridge()).toBe(false);
    eventBridge(() => Promise.resolve(() => {}));
    expect(hasTauriEventBridge()).toBe(true);
  });

  test("the best-effort subscribe warns on a refusal and resolves a no-op", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    eventBridge(() => Promise.reject(new Error("event.listen not allowed")));
    const subscribed = onTauriEvent("terminal-background-opacity", () => {});
    await expect(subscribed).resolves.toBeTypeOf("function");
    const off = await subscribed;
    expect(off).toBeTypeOf("function");
    off();
    expect(warn).toHaveBeenCalledTimes(1);

    eventBridge(() => {
      throw new Error("listen threw");
    });
    await expect(onTauriEvent("titlebar-tabs-preference", () => {})).resolves.toBeTypeOf("function");
    expect(warn).toHaveBeenCalledTimes(2);
  });

  test("the transport recovery listener the page vouches for rejects when the host refuses it, and installs on a later try", async () => {
    resetMobileRecoveryForTests();
    let refuse = true;
    const listen = vi.fn(() => (refuse ? Promise.reject(new Error("event.listen not allowed")) : Promise.resolve(() => {})));
    eventBridge(listen);
    try {
      await expect(listenForTransportReplacement()).rejects.toThrow("event.listen not allowed");
      refuse = false;
      await expect(listenForTransportReplacement()).resolves.toBeUndefined();
      expect(listen).toHaveBeenCalledTimes(2);
      expect(listen).toHaveBeenLastCalledWith("mobile-recovery-state", expect.any(Function));
    } finally {
      resetMobileRecoveryForTests();
    }
  });
});
