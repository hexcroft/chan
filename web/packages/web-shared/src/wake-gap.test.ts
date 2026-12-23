// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { installResumeWakeListeners, WAKE_COALESCE_MS, WAKE_GAP_MS, WAKE_PROBE_MS, type WakeReason } from "./wake-gap";

let visibility: DocumentVisibilityState = "visible";

function setVisibility(state: DocumentVisibilityState): void {
  visibility = state;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

function dispatchPersistedPageshow(): void {
  const ev = new Event("pageshow") as Event & { persisted: boolean };
  Object.defineProperty(ev, "persisted", { value: true });
  window.dispatchEvent(ev);
}

beforeEach(() => {
  vi.useFakeTimers();
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
});

afterEach(() => {
  vi.useRealTimers();
});

describe("installResumeWakeListeners coalescing and gap reset", () => {
  test("visibility hidden-to-visible resets the gap detector sample so the next tick does not double-fire", () => {
    let clock = 1_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    setVisibility("hidden");
    // Simulate a sleep well past WAKE_GAP_MS while hidden.
    clock += WAKE_GAP_MS + 10_000;
    setVisibility("visible");
    expect(onWake).toHaveBeenCalledTimes(1);

    // The delayed interval tick runs shortly after resume: sample was reset, so
    // it must not fire a second wake even past the burst coalesce window.
    clock += WAKE_PROBE_MS;
    vi.advanceTimersByTime(WAKE_PROBE_MS);
    expect(onWake).toHaveBeenCalledTimes(1);
    dispose();
  });

  test("burst of visibilitychange, persisted pageshow, and online fires onWake once", () => {
    let clock = 5_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    setVisibility("hidden");
    clock += WAKE_GAP_MS + 5_000;
    setVisibility("visible");
    clock += 10;
    dispatchPersistedPageshow();
    clock += 20;
    window.dispatchEvent(new Event("online"));
    clock += WAKE_PROBE_MS;
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(onWake).toHaveBeenCalledTimes(1);

    // After the coalesce window passes, a genuinely new wake fires again.
    clock += 1_000;
    window.dispatchEvent(new Event("online"));
    expect(onWake).toHaveBeenCalledTimes(2);
    dispose();
  });

  test("a wall clock set backwards is treated as not recent and does not suppress wakes", () => {
    let clock = 50_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    window.dispatchEvent(new Event("online"));
    expect(onWake).toHaveBeenCalledTimes(1);

    // Wall clock jumps backwards by 30 seconds: must not suppress the next wake.
    clock -= 30_000;
    window.dispatchEvent(new Event("online"));
    expect(onWake).toHaveBeenCalledTimes(2);
    dispose();
  });

  test("default-option subscribers share one interval and release it when the last unsubscribes", () => {
    const setIntervalSpy = vi.spyOn(globalThis, "setInterval");
    const clearIntervalSpy = vi.spyOn(globalThis, "clearInterval");
    const a = vi.fn();
    const b = vi.fn();
    const c = vi.fn();

    const d1 = installResumeWakeListeners(a);
    const d2 = installResumeWakeListeners(b);
    const d3 = installResumeWakeListeners(c);
    expect(setIntervalSpy).toHaveBeenCalledTimes(1);

    window.dispatchEvent(new Event("online"));
    expect(a).toHaveBeenCalledTimes(1);
    expect(b).toHaveBeenCalledTimes(1);
    expect(c).toHaveBeenCalledTimes(1);

    d1();
    d2();
    expect(clearIntervalSpy).not.toHaveBeenCalled();
    d3();
    expect(clearIntervalSpy).toHaveBeenCalledTimes(1);
    setIntervalSpy.mockRestore();
    clearIntervalSpy.mockRestore();
  });

  test("shared detector skips a subscriber disposed by an earlier subscriber during delivery", () => {
    let disposeB: (() => void) | null = null;
    const b = vi.fn();
    const a = vi.fn(() => {
      disposeB?.();
    });

    const disposeA = installResumeWakeListeners(a);
    disposeB = installResumeWakeListeners(b);
    try {
      window.dispatchEvent(new Event("online"));
      expect(a).toHaveBeenCalledTimes(1);
      expect(b).not.toHaveBeenCalled();
    } finally {
      disposeA();
      disposeB?.();
    }
  });

  test("shared detector tears down cleanly when delivery disposes every subscriber and restarts for a later subscriber", () => {
    const setIntervalSpy = vi.spyOn(globalThis, "setInterval");
    const clearIntervalSpy = vi.spyOn(globalThis, "clearInterval");
    let disposeA: (() => void) | null = null;
    let disposeB: (() => void) | null = null;
    let disposeC: (() => void) | null = null;
    const b = vi.fn();
    const a = vi.fn(() => {
      disposeA?.();
      disposeB?.();
    });

    disposeA = installResumeWakeListeners(a);
    disposeB = installResumeWakeListeners(b);
    try {
      expect(setIntervalSpy).toHaveBeenCalledTimes(1);

      window.dispatchEvent(new Event("online"));
      expect(a).toHaveBeenCalledTimes(1);
      expect(b).not.toHaveBeenCalled();
      expect(clearIntervalSpy).toHaveBeenCalledTimes(1);

      // Installing a new subscriber after teardown starts a fresh detector.
      vi.setSystemTime(Date.now() + 1_000);
      const c = vi.fn();
      disposeC = installResumeWakeListeners(c);
      expect(setIntervalSpy).toHaveBeenCalledTimes(2);
      window.dispatchEvent(new Event("online"));
      expect(c).toHaveBeenCalledTimes(1);
      disposeC();
      disposeC = null;
      expect(clearIntervalSpy).toHaveBeenCalledTimes(2);
    } finally {
      disposeA?.();
      disposeB?.();
      disposeC?.();
      setIntervalSpy.mockRestore();
      clearIntervalSpy.mockRestore();
    }
  });

  test("a throwing subscriber on the shared detector does not stop subsequent subscribers", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const bad = vi.fn(() => {
      throw new Error("listener boom");
    });
    const good = vi.fn();

    const d1 = installResumeWakeListeners(bad);
    const d2 = installResumeWakeListeners(good);
    try {
      window.dispatchEvent(new Event("online"));
      expect(bad).toHaveBeenCalledTimes(1);
      expect(good).toHaveBeenCalledTimes(1);
      expect(errSpy).toHaveBeenCalledTimes(1);
    } finally {
      d1();
      d2();
      errSpy.mockRestore();
    }
  });
});

describe("a wake's reason and a thaw from a freeze", () => {
  test.each<[WakeReason, (clock: { t: number }) => void]>([
    ["gap", (clock) => {
      clock.t += WAKE_GAP_MS + 1;
      vi.advanceTimersByTime(WAKE_PROBE_MS);
    }],
    ["visible", () => {
      setVisibility("hidden");
      setVisibility("visible");
    }],
    ["pageshow", () => dispatchPersistedPageshow()],
    ["online", () => window.dispatchEvent(new Event("online"))],
    ["resume", () => document.dispatchEvent(new Event("resume"))],
  ])("a %s signal wakes once with that reason", (reason, signal) => {
    const clock = { t: 1_000 };
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock.t });

    signal(clock);

    expect(onWake.mock.calls).toEqual([[reason]]);
    dispose();
  });

  test("a resume at the document resets the sample, so the first tick after a frozen spell past WAKE_GAP_MS does not wake again", () => {
    let clock = 1_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    // A frozen page runs no timers: the wall clock moves past the gap with no tick, and the thaw fires `resume` at the document.
    clock += WAKE_GAP_MS + 2_000;
    document.dispatchEvent(new Event("resume"));
    const atThaw = onWake.mock.calls.map((c) => c[0]);
    clock += WAKE_PROBE_MS;
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect({ atThaw, afterTick: onWake.mock.calls.map((c) => c[0]) }).toEqual({ atThaw: ["resume"], afterTick: ["resume"] });
    dispose();
  });

  test.each([
    ["resume", "visible"],
    ["visible", "resume"],
  ] as const)("a %s then a %s within WAKE_COALESCE_MS are one wake, with the first one's reason", (first, second) => {
    let clock = 1_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });
    const fire = (signal: "resume" | "visible"): void => {
      if (signal === "resume") document.dispatchEvent(new Event("resume"));
      else setVisibility("visible");
    };

    setVisibility("hidden");
    clock += WAKE_GAP_MS + 2_000;
    fire(first);
    clock += WAKE_COALESCE_MS - 1;
    fire(second);

    expect(onWake.mock.calls).toEqual([[first]]);
    dispose();
  });

  test("default-option subscribers each hear every wake's reason through the shared detector", () => {
    const a = vi.fn();
    const b = vi.fn();
    const da = installResumeWakeListeners(a);
    const db = installResumeWakeListeners(b);
    try {
      document.dispatchEvent(new Event("resume"));
      vi.setSystemTime(Date.now() + WAKE_COALESCE_MS + 1);
      window.dispatchEvent(new Event("online"));

      expect({ a: a.mock.calls, b: b.mock.calls }).toEqual({ a: [["resume"], ["online"]], b: [["resume"], ["online"]] });
    } finally {
      da();
      db();
    }
  });
});

describe("a freeze and the thaw after it", () => {
  function freeze(): void {
    document.dispatchEvent(new Event("freeze"));
  }

  test.each<[string, () => void]>([
    ["an earlier thaw", () => {
      freeze();
      document.dispatchEvent(new Event("resume"));
    }],
    ["a return online", () => window.dispatchEvent(new Event("online"))],
  ])("a thaw 100 ms after the wake of %s, with a freeze between them, is a wake of its own", (_, earlier) => {
    let clock = 1_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    earlier();
    const first = onWake.mock.calls.length;
    freeze();
    clock += 100;
    document.dispatchEvent(new Event("resume"));

    expect({ first, after: onWake.mock.calls.length, last: onWake.mock.calls.at(-1) }).toEqual({ first: 1, after: 2, last: ["resume"] });
    dispose();
  });

  test.each<[string, (clock: { t: number }) => void]>([
    ["visible", () => setVisibility("visible")],
    ["pageshow", () => dispatchPersistedPageshow()],
    ["online", () => window.dispatchEvent(new Event("online"))],
    ["gap", (clock) => {
      clock.t += WAKE_GAP_MS + 1;
      vi.advanceTimersByTime(WAKE_PROBE_MS);
    }],
  ])("a %s as the first signal after a freeze wakes with the reason resume", (_, signal) => {
    const clock = { t: 1_000 };
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock.t });

    setVisibility("hidden");
    freeze();
    signal(clock);

    expect(onWake.mock.calls).toEqual([["resume"]]);
    dispose();
  });

  test("the other signals of the thaw coalesce into its first, and a wake past the window has its own reason", () => {
    let clock = 1_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    setVisibility("hidden");
    freeze();
    clock += 2_000;
    setVisibility("visible");
    clock += 10;
    document.dispatchEvent(new Event("resume"));
    clock += 10;
    dispatchPersistedPageshow();
    clock += 10;
    window.dispatchEvent(new Event("online"));
    const thaw = onWake.mock.calls.map((c) => c[0]);
    clock += WAKE_COALESCE_MS;
    window.dispatchEvent(new Event("online"));

    expect({ thaw, after: onWake.mock.calls.map((c) => c[0]) }).toEqual({ thaw: ["resume"], after: ["resume", "online"] });
    dispose();
  });

  test("the first signal after a freeze resets the sample, so the first tick after a frozen spell past WAKE_GAP_MS does not wake again", () => {
    let clock = 1_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    setVisibility("hidden");
    freeze();
    clock += WAKE_GAP_MS + 2_000;
    setVisibility("visible");
    clock += WAKE_PROBE_MS;
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(onWake.mock.calls).toEqual([["resume"]]);
    dispose();
  });

  test("a freeze with no thaw after it wakes nothing, however long the probe ticks on", () => {
    let clock = 1_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    freeze();
    for (let i = 0; i < 3; i += 1) {
      clock += WAKE_PROBE_MS;
      vi.advanceTimersByTime(WAKE_PROBE_MS);
    }
    const frozen = onWake.mock.calls.length;
    document.dispatchEvent(new Event("resume"));

    expect({ frozen, thaw: onWake.mock.calls }).toEqual({ frozen: 0, thaw: [["resume"]] });
    dispose();
  });
});
