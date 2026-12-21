// @vitest-environment jsdom
//
// The page's registration with the host's close preflight: the vocabulary
// read with the protocol declared, an older app known only by a read that
// lacks the registration, the retry of a failed read or registration on
// focus and visibility at most once a second, the strict transport recovery
// listener confirmed before the page says it is ready, and the replay of
// transport replacements every registration answer carries, acknowledged
// only once every consumer took it.
//
// Each test loads fresh module instances (the vocabulary cache, the standing
// and the consumed generation are page-lifetime) against a fake desktop.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { emitHostEvent, fakeHost, microtasks, OLDER_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";

type Controller = typeof import("./closePreflight.svelte");
type Registration = typeof import("./closePreflightRegistration");
type Recovery = typeof import("../api/mobileRecovery");
type Desktop = typeof import("../api/desktop");

let host: FakeHost;
let cp: Controller;
let reg: Registration;
let recovery: Recovery;
let desktop: Desktop;
let stop: (() => void) | null = null;

beforeEach(async () => {
  vi.useFakeTimers();
  vi.resetModules();
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  stop?.();
  stop = null;
  cp?.resetClosePreflightForTests();
  recovery?.resetMobileRecoveryForTests();
  host?.remove();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

async function load(options: Parameters<typeof fakeHost>[0] = {}): Promise<void> {
  host = fakeHost(options);
  desktop = await import("../api/desktop");
  recovery = await import("../api/mobileRecovery");
  reg = await import("./closePreflightRegistration");
  cp = await import("./closePreflight.svelte");
}

async function start(): Promise<void> {
  stop = cp.startClosePreflight();
  await microtasks(40);
}

function registrations(): Array<Record<string, unknown>> {
  return host.sent("close_preflight_register") as Array<Record<string, unknown>>;
}

function focus(): void {
  window.dispatchEvent(new FocusEvent("focus"));
}

describe("registration", () => {
  test("installs both host event listeners before it registers", async () => {
    await load();
    let heardDuringRegister = 0;
    host.answer("close_preflight_register", (args) => {
      const documentId = (args as { documentId: string }).documentId;
      host.request({ requestId: "r-early", documentId, action: "quit", mode: "report_only", drainMs: 0, activeTransfer: "none" });
      host.finalize({ operationId: "o", requestId: "f-early", documentId, action: "renew_lease", leaseMs: 6000 });
      heardDuringRegister = host.sent("close_preflight_ack").length + host.sent("close_preflight_finalized").length;
      return { replacementGeneration: 0, latestReadySequence: null };
    });
    await start();

    expect(heardDuringRegister).toBe(2);
  });

  test("declares the protocol on every vocabulary read, a retry included, and registers the page's document", async () => {
    await load({ commands: null });
    await start();
    host.answer("native_vocabulary", () => ({ version: "0.140.0", build: "t", commands: ["close_preflight_register"] }));
    vi.advanceTimersByTime(1_000);
    focus();
    await microtasks(40);

    expect({
      reads: host.sent("native_vocabulary"),
      registered: registrations().map((r) => [r.documentId, r.protocolVersion, r.recoveryListenerReady]),
      mode: reg.closeHostMode(),
    }).toEqual({
      reads: [{ preflightProtocol: 1 }, { preflightProtocol: 1 }],
      registered: [[cp.closeDocumentId(), 1, false]],
      mode: "preflight",
    });
  });

  test("an app whose vocabulary lacks the registration is older: no registration, and its paths apply", async () => {
    await load({ commands: OLDER_COMMANDS });
    await start();
    const barrier = await import("./closeBarrier.svelte");

    expect({
      registered: registrations(),
      mode: reg.closeHostMode(),
      mutates: reg.mayMutateServerBeforeHost(),
      frozen: barrier.isPageFrozen(),
      standing: desktop.closePreflightStanding(),
    }).toEqual({ registered: [], mode: "legacy", mutates: true, frozen: false, standing: "undeclared" });
  });

  test("a registered page closes only through the host, and a browser through its own paths", async () => {
    await load();
    await start();
    const registered = [reg.closeHostMode(), reg.mayMutateServerBeforeHost()];
    host.remove();

    expect({ registered, browser: [reg.closeHostMode(), reg.mayMutateServerBeforeHost()] }).toEqual({
      registered: ["preflight", false],
      browser: ["browser", true],
    });
  });

  test("a vocabulary that cannot be read is indeterminate, never older: it fails closed", async () => {
    await load({ commands: null });
    await start();

    expect({ mode: reg.closeHostMode(), mutates: reg.mayMutateServerBeforeHost(), standing: desktop.closePreflightStanding() }).toEqual({
      mode: "indeterminate",
      mutates: false,
      standing: "indeterminate",
    });
  });

  test("a failed read is tried again on focus or visibility at most once a second", async () => {
    await load({ commands: null });
    await start();
    focus();
    await microtasks(40);
    const within = host.sent("native_vocabulary").length;
    vi.advanceTimersByTime(1_000);
    document.dispatchEvent(new Event("visibilitychange"));
    await microtasks(40);
    focus();
    await microtasks(40);

    expect({ within, after: host.sent("native_vocabulary").length }).toEqual({ within: 1, after: 2 });
  });

  test("a refused registration is indeterminate and is tried again; a reload asks for that retry", async () => {
    await load();
    let refuse = true;
    host.answer("close_preflight_register", () => {
      if (refuse) throw new Error("window has no active incarnation");
      return { replacementGeneration: 0, latestReadySequence: null };
    });
    await start();
    const standing = desktop.closePreflightStanding();
    refuse = false;
    vi.advanceTimersByTime(1_000);
    await expect(desktop.reloadWindow()).rejects.toThrow("the app has not confirmed this window yet");
    await microtasks(40);

    expect({ standing, after: desktop.closePreflightStanding(), registrations: registrations().length }).toEqual({
      standing: "indeterminate",
      after: "registered",
      registrations: 2,
    });
  });

  test("a close the person starts while indeterminate is refused with a status line and retries", async () => {
    await load({ commands: null, label: "lib-0a1b2c3d::w-1" });
    await start();
    host.answer("native_vocabulary", () => ({ version: "0.140.0", build: "t", commands: ["close_preflight_register"] }));
    vi.advanceTimersByTime(1_000);
    const started = cp.beginWindowClose({ source: "red-dot" });
    await microtasks(40);

    expect({ started, status: cp.closeView.status, reads: host.sent("native_vocabulary").length, mode: reg.closeHostMode() }).toEqual({
      started: "refused",
      status: "the app has not confirmed this window yet, so it was not closed; try again in a moment",
      reads: 2,
      mode: "preflight",
    });
  });

  test("a phone's Hide retries an unacknowledged recovery listener before leaving for Computers", async () => {
    await load({ events: true, label: "main", commands: ["close_preflight_register", "mobile_back_to_computers"] });
    const { flushAndHideWindow } = await import("./closeConfirm.svelte");
    host.answer("close_preflight_register", () => {
      if (registrations().length === 2) throw new Error("ready answer lost");
      return { replacementGeneration: 0, latestReadySequence: null };
    });
    host.answer("mobile_back_to_computers", () => ({ outcome: "navigated" }));
    await start();
    vi.advanceTimersByTime(1_000);
    await flushAndHideWindow();
    await microtasks(40);

    expect(registrations().map((r) => r.recoveryListenerReady)).toEqual([false, true, true]);
    expect(host.sent("mobile_back_to_computers")).toEqual([undefined]);
  });

  test("with an event bridge, registers not ready, confirms the strict recovery listener, then registers ready", async () => {
    await load({ events: true });
    await start();

    expect(registrations().map((r) => r.recoveryListenerReady)).toEqual([false, true]);
  });

  test.each([
    ["focus", () => focus()],
    ["the page becoming visible", () => void document.dispatchEvent(new Event("visibilitychange"))],
    ["a close the person starts", () => void cp.beginWindowClose({ source: "red-dot" })],
    ["a phone's Close of the window", () => void cp.requestHostWindowClose()],
  ])("a ready registration that failed is sent again on %s, with the listener installed once, and the replacement its answer names is taken", async (_name, again) => {
    await load({ events: true });
    const bridge = (window as unknown as { __TAURI__: { event: { listen: (...args: unknown[]) => Promise<unknown> } } }).__TAURI__.event;
    const listen = vi.spyOn(bridge, "listen");
    let lose = true;
    host.answer("close_preflight_register", (args) => {
      const ready = (args as { recoveryListenerReady: boolean }).recoveryListenerReady;
      if (ready && lose) throw new Error("answer lost");
      return { replacementGeneration: ready ? 1 : 0, latestReadySequence: null };
    });
    let deliveries = 0;
    recovery.onMobileTransportReplaced(() => deliveries++);
    await start();
    const first = registrations().map((r) => r.recoveryListenerReady);
    lose = false;
    vi.advanceTimersByTime(1_000);
    again();
    await microtasks(40);

    expect({
      first,
      after: registrations().slice(first.length).map((r) => [r.recoveryListenerReady, r.acknowledgedReplacementGeneration ?? null]),
      listens: listen.mock.calls.length,
      deliveries,
    }).toEqual({
      first: [false, true],
      after: [
        [true, null],
        [true, 1],
      ],
      listens: 1,
      deliveries: 1,
    });
  });

  test("an event bridge that comes after the page's consumers subscribed is listened to at the next retry, and only then is the listener called ready", async () => {
    await load();
    let deliveries = 0;
    recovery.onMobileTransportReplaced(() => deliveries++);
    await start();
    const before = registrations().map((r) => r.recoveryListenerReady);
    const handlers: Array<(e: { payload: unknown }) => void> = [];
    const listen = vi.fn(async (_event: string, handler: (e: { payload: unknown }) => void) => {
      handlers.push(handler);
      return () => {};
    });
    Object.defineProperty(window, "__TAURI__", { configurable: true, value: { event: { listen } } });
    vi.advanceTimersByTime(1_000);
    focus();
    await microtasks(40);
    const payload = { phase: "ready", sequence: 3, replaced: true, affectsCurrentPage: true, gatewayId: null, error: null, replacementGeneration: 1 };
    for (const handler of handlers) handler({ payload });
    await microtasks(40);

    expect({
      before,
      listens: listen.mock.calls.map(([event]) => event),
      registered: registrations().map((r) => [r.recoveryListenerReady, r.acknowledgedReplacementGeneration ?? null]),
      deliveries,
    }).toEqual({
      before: [false],
      listens: ["mobile-recovery-state"],
      registered: [
        [false, null],
        [true, null],
        [true, 1],
      ],
      deliveries: 1,
    });
  });

  test("an acknowledgement sent before the host heard the listener is ready counts for nothing: it is sent again on a registration that says ready", async () => {
    await load({ events: true });
    const bridge = (window as unknown as { __TAURI__: { event: { listen: (...args: unknown[]) => Promise<unknown> } } }).__TAURI__.event;
    const install = bridge.listen;
    let allow = false;
    bridge.listen = async (...args: unknown[]) => {
      if (!allow) throw new Error("listen not allowed");
      return install(...args);
    };
    host.answer("close_preflight_register", () => ({ replacementGeneration: 2, latestReadySequence: null }));
    recovery.onMobileTransportReplaced(() => {});
    await start();
    const early = registrations().map((r) => [r.recoveryListenerReady, r.acknowledgedReplacementGeneration ?? null]);
    allow = true;
    vi.advanceTimersByTime(1_000);
    focus();
    await microtasks(40);

    expect({
      early,
      after: registrations().slice(early.length).map((r) => [r.recoveryListenerReady, r.acknowledgedReplacementGeneration ?? null]),
    }).toEqual({
      early: [
        [false, null],
        [false, 2],
      ],
      after: [
        [true, null],
        [true, 2],
      ],
    });
  });

  test("a recovery listener the bridge refuses never reads as ready", async () => {
    await load({ events: true });
    (window as unknown as { __TAURI__: { event: { listen: unknown } } }).__TAURI__.event.listen = async () => {
      throw new Error("listen not allowed");
    };
    await start();

    expect(registrations().map((r) => r.recoveryListenerReady)).toEqual([false]);
  });
});

describe("the replacement replay", () => {
  test("a generation in a registration answer is delivered to every consumer, then acknowledged", async () => {
    await load();
    const order: string[] = [];
    host.answer("close_preflight_register", (args) => {
      const acked = (args as { acknowledgedReplacementGeneration?: number }).acknowledgedReplacementGeneration;
      order.push(`register:${acked ?? "-"}`);
      return { replacementGeneration: 3, latestReadySequence: acked === undefined ? null : 9 };
    });
    recovery.onMobileTransportReplaced(() => order.push("doc"));
    recovery.onMobileTransportReplaced(() => order.push("watch"));
    await start();

    expect({ order, consumed: recovery.consumedReplacementGeneration() }).toEqual({
      order: ["register:-", "doc", "watch", "register:3"],
      consumed: 3,
    });
  });

  test("G+1 answering the acknowledgement of G is consumed and acknowledged too", async () => {
    await load();
    host.answer("close_preflight_register", (args) => {
      const acked = (args as { acknowledgedReplacementGeneration?: number }).acknowledgedReplacementGeneration;
      return { replacementGeneration: acked === undefined ? 1 : acked === 1 ? 2 : 2, latestReadySequence: null };
    });
    let deliveries = 0;
    recovery.onMobileTransportReplaced(() => deliveries++);
    await start();

    expect({
      acks: registrations().map((r) => r.acknowledgedReplacementGeneration ?? null),
      deliveries,
      consumed: recovery.consumedReplacementGeneration(),
    }).toEqual({ acks: [null, 1, 2], deliveries: 2, consumed: 2 });
  });

  test.each([
    ["generation 0", { replacementGeneration: 0, latestReadySequence: null }],
    ["a null generation", { replacementGeneration: null, latestReadySequence: 4 }],
    ["no generation", { latestReadySequence: 4 }],
  ])("%s names no replacement: nothing delivered or acknowledged", async (_name, answer) => {
    await load();
    host.answer("close_preflight_register", () => answer);
    let deliveries = 0;
    recovery.onMobileTransportReplaced(() => deliveries++);
    await start();

    expect({ deliveries, registrations: registrations().length }).toEqual({ deliveries: 0, registrations: 1 });
  });

  test("a consumer that throws holds the acknowledgement until the fan-out's retry delivers to it", async () => {
    await load();
    host.answer("close_preflight_register", () => ({ replacementGeneration: 5, latestReadySequence: null }));
    let fail = true;
    recovery.onMobileTransportReplaced(() => {
      if (fail) throw new Error("not yet");
    });
    vi.spyOn(console, "error").mockImplementation(() => {});
    await start();
    const held = registrations().length;
    fail = false;
    vi.advanceTimersByTime(500);
    await microtasks(40);

    expect({ held, acks: registrations().map((r) => r.acknowledgedReplacementGeneration ?? null) }).toEqual({
      held: 1,
      acks: [null, 5],
    });
  });

  test("an acknowledgement whose answer was lost is sent again on the next focus", async () => {
    await load();
    let lose = true;
    host.answer("close_preflight_register", (args) => {
      const acked = (args as { acknowledgedReplacementGeneration?: number }).acknowledgedReplacementGeneration;
      if (acked !== undefined && lose) throw new Error("answer lost");
      return { replacementGeneration: 2, latestReadySequence: null };
    });
    await start();
    lose = false;
    vi.advanceTimersByTime(1_000);
    focus();
    await microtasks(40);

    expect(registrations().map((r) => r.acknowledgedReplacementGeneration ?? null)).toEqual([null, 2, 2]);
  });

  test("a live replacement event is acknowledged once every consumer took it; its duplicate is not delivered again", async () => {
    await load({ events: true });
    let deliveries = 0;
    recovery.onMobileTransportReplaced(() => deliveries++);
    await start();
    const event = { phase: "ready", sequence: 10, replaced: true, affectsCurrentPage: true, gatewayId: null, error: null, replacementGeneration: 4 };
    emitHostEvent("mobile-recovery-state", event);
    await microtasks(40);
    emitHostEvent("mobile-recovery-state", { ...event, sequence: 11 });
    await microtasks(40);

    expect({ deliveries, acks: registrations().map((r) => r.acknowledgedReplacementGeneration ?? null).filter((g) => g !== null) }).toEqual({
      deliveries: 1,
      acks: [4],
    });
  });
});
