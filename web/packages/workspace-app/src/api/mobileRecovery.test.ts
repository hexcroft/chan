// Delivery of native transport replacements to the page's consumers: each
// consumer takes a replacement once, one that throws is tried again alone,
// and a generation the host counts is consumed only once every consumer has
// taken it.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import * as mobileRecovery from "./mobileRecovery";
import {
  onMobileTransportReplaced,
  setMobileRecoveryEventBridge,
  type MobileRecoveryStatePayload,
} from "./mobileRecovery";

let handler: ((payload: MobileRecoveryStatePayload) => void) | null = null;
let disposed = 0;

function installBridge(): void {
  setMobileRecoveryEventBridge((h) => {
    handler = h;
    return Promise.resolve(() => {
      disposed += 1;
      if (handler === h) handler = null;
    });
  });
}

function emit(payload: MobileRecoveryStatePayload): void {
  handler?.(payload);
}

function replaced(sequence: number, replacementGeneration?: number | null): MobileRecoveryStatePayload {
  return {
    phase: "ready",
    sequence,
    replaced: true,
    affectsCurrentPage: true,
    ...(replacementGeneration !== undefined ? { replacementGeneration } : {}),
  };
}

beforeEach(() => {
  vi.useFakeTimers();
  handler = null;
  disposed = 0;
  installBridge();
  vi.spyOn(console, "error").mockImplementation(() => {});
});

afterEach(() => {
  mobileRecovery.resetMobileRecoveryForTests?.();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("transport replacement delivery", () => {
  test("a consumer that throws is tried again alone until it takes the replacement, and the others run once", async () => {
    const first = vi.fn();
    let failures = 2;
    const second = vi.fn(() => {
      if (failures-- > 0) throw new Error("not yet");
    });
    const offFirst = onMobileTransportReplaced(first);
    const offSecond = onMobileTransportReplaced(second);

    emit(replaced(1, 1));
    expect(first).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledTimes(1);
    // The same replacement told again while one consumer still owes it runs
    // that one only, and one that joins after it is owed nothing.
    emit(replaced(2, 1));
    expect(first).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledTimes(2);
    const late = vi.fn();
    const offLate = onMobileTransportReplaced(late);

    await vi.advanceTimersByTimeAsync(10_000);
    expect(second).toHaveBeenCalledTimes(3);
    expect(first).toHaveBeenCalledTimes(1);
    expect(late).not.toHaveBeenCalled();
    offFirst();
    offSecond();
    offLate();
  });

  test("a counted replacement told again runs nothing, whatever later sequence it rides", () => {
    const cb = vi.fn();
    const off = onMobileTransportReplaced(cb);
    emit(replaced(10, 5));
    emit(replaced(11, 5));
    expect(cb).toHaveBeenCalledTimes(1);
    emit(replaced(12, 6));
    expect(cb).toHaveBeenCalledTimes(2);
    off();
  });

  test("a counted replacement is delivered even on a sequence lower than one heard before", () => {
    const cb = vi.fn();
    const off = onMobileTransportReplaced(cb);
    emit(replaced(20, 1));
    emit(replaced(5, 2));
    expect(cb).toHaveBeenCalledTimes(2);
    off();
  });

  test("a replacement with no generation, or a null one, is told apart by its sequence", () => {
    const cb = vi.fn();
    const off = onMobileTransportReplaced(cb);
    emit(replaced(1));
    emit(replaced(1));
    expect(cb).toHaveBeenCalledTimes(1);
    emit(replaced(2, null));
    expect(cb).toHaveBeenCalledTimes(2);
    emit({ ...replaced(3), affectsCurrentPage: false });
    emit({ ...replaced(4), phase: "listeners-ready" });
    expect(cb).toHaveBeenCalledTimes(2);
    off();
  });

  test("the consumed generation moves, and is told, only once every consumer has taken it", async () => {
    const consumed = vi.fn();
    mobileRecovery.onReplacementGenerationConsumed(consumed);
    let failures = 1;
    onMobileTransportReplaced(() => {});
    onMobileTransportReplaced(() => {
      if (failures-- > 0) throw new Error("not yet");
    });

    emit(replaced(1, 3));
    expect(mobileRecovery.consumedReplacementGeneration()).toBe(0);
    expect(consumed).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(500);
    expect(mobileRecovery.consumedReplacementGeneration()).toBe(3);
    expect(consumed).toHaveBeenCalledTimes(1);
    expect(consumed).toHaveBeenCalledWith(3);
  });

  test("a registration answer delivers its generation once and answers delivered again after a lost acknowledgement; generation 0 is the baseline", () => {
    const cb = vi.fn();
    onMobileTransportReplaced(cb);
    expect(mobileRecovery.deliverTransportReplacement(0)).toBe(true);
    expect(cb).not.toHaveBeenCalled();

    expect(mobileRecovery.deliverTransportReplacement(2)).toBe(true);
    expect(cb).toHaveBeenCalledTimes(1);
    // The acknowledgement's reply was lost and the answer comes again: the
    // page acknowledges again with nothing redialed.
    expect(mobileRecovery.deliverTransportReplacement(2)).toBe(true);
    emit(replaced(1, 2));
    expect(cb).toHaveBeenCalledTimes(1);

    // A newer one answering that acknowledgement is consumed in its turn.
    expect(mobileRecovery.deliverTransportReplacement(3)).toBe(true);
    expect(cb).toHaveBeenCalledTimes(2);
    expect(mobileRecovery.consumedReplacementGeneration()).toBe(3);
  });

  test("a newer generation while an older one is still owed runs every consumer for it, and only the newer is consumed", async () => {
    const consumed = vi.fn();
    mobileRecovery.onReplacementGenerationConsumed(consumed);
    const first = vi.fn();
    let failures = 1;
    const second = vi.fn(() => {
      if (failures-- > 0) throw new Error("not yet");
    });
    onMobileTransportReplaced(first);
    onMobileTransportReplaced(second);

    expect(mobileRecovery.deliverTransportReplacement(1)).toBe(false);
    expect(mobileRecovery.deliverTransportReplacement(2)).toBe(true);
    expect(first).toHaveBeenCalledTimes(2);
    expect(second).toHaveBeenCalledTimes(2);
    expect(consumed.mock.calls).toEqual([[2]]);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(second).toHaveBeenCalledTimes(2);
  });

  test("a consumer that leaves while it is owed lets the generation be consumed", () => {
    onMobileTransportReplaced(() => {});
    const off = onMobileTransportReplaced(() => {
      throw new Error("never");
    });
    expect(mobileRecovery.deliverTransportReplacement(4)).toBe(false);
    expect(mobileRecovery.consumedReplacementGeneration()).toBe(0);
    off();
    expect(mobileRecovery.consumedReplacementGeneration()).toBe(4);
  });

  test("a refused listener installs nothing, and a later call installs it", async () => {
    let calls = 0;
    setMobileRecoveryEventBridge((h) => {
      calls += 1;
      if (calls === 1) return Promise.reject(new Error("listen refused"));
      handler = h;
      return Promise.resolve(() => {});
    });
    await expect(mobileRecovery.listenForTransportReplacement()).rejects.toThrow("listen refused");
    expect(handler).toBeNull();
    await expect(mobileRecovery.listenForTransportReplacement()).resolves.toBeUndefined();
    expect(calls).toBe(2);

    const cb = vi.fn();
    onMobileTransportReplaced(cb);
    expect(calls).toBe(2);
    emit(replaced(1, 1));
    expect(cb).toHaveBeenCalledTimes(1);
  });

  test("a page with no event bridge installs nothing: the listener the page vouches for rejects, and a bridge that comes later is listened to", async () => {
    let present = false;
    let installs = 0;
    setMobileRecoveryEventBridge((h) => {
      if (!present) return Promise.resolve(null);
      installs += 1;
      handler = h;
      return Promise.resolve(() => {});
    });
    const cb = vi.fn();
    onMobileTransportReplaced(cb);
    await expect(mobileRecovery.listenForTransportReplacement()).rejects.toThrow("no transport recovery listener was installed");
    present = true;
    await expect(mobileRecovery.listenForTransportReplacement()).resolves.toBeUndefined();
    emit(replaced(1, 1));

    expect({ installs, heard: cb.mock.calls.length }).toEqual({ installs: 1, heard: 1 });
  });

  test("the listener the page asked for stays when its last consumer leaves", async () => {
    await mobileRecovery.listenForTransportReplacement();
    const off = onMobileTransportReplaced(() => {});
    off();
    expect(disposed).toBe(0);
    expect(handler).not.toBeNull();
  });

  // The page vouches for this listener to the host, so with no bridge
  // registered yet it takes the desktop module's strict subscribe, whose
  // refusal reaches the caller.
  test("with no bridge registered, the listener comes from the strict subscribe and its refusal rejects", async () => {
    vi.resetModules();
    const strict = vi.fn(() => Promise.reject(new Error("listen refused")));
    const bestEffort = vi.fn(() => Promise.resolve(() => {}));
    vi.doMock("./desktop", () => ({ listenTauriEventStrict: strict, onTauriEvent: bestEffort }));
    try {
      const fresh = await import("./mobileRecovery");
      await expect(fresh.listenForTransportReplacement()).rejects.toThrow("listen refused");
      expect(strict).toHaveBeenCalledWith("mobile-recovery-state", expect.any(Function));
      expect(bestEffort).not.toHaveBeenCalled();
    } finally {
      vi.doUnmock("./desktop");
      vi.resetModules();
    }
  });
});
