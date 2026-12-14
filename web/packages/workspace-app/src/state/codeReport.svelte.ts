import { ApiError } from "../api/errors";
import { request } from "../api/transport";

type Phase = "idle" | "building" | "ready" | "failed" | "disabled";
type Status = { state: Phase; processed: number; total: number };

export const codeReport = $state({ phase: "idle" as Phase, processed: 0, total: 0, settings: 0 });
export function reportProgress(): string {
  const { phase, processed, total } = codeReport;
  return phase === "building" && total > 0 ? `Counting code · ${processed.toLocaleString()}/${total.toLocaleString()} files` : "Preparing code report";
}

type Waiter = { resolve: () => void; reject: (e: unknown) => void };
const waiters = new Set<Waiter>();
let controller: AbortController | undefined;
let layerChanged: (() => void) | undefined;
let pendingLayer = false;

/// Route both WebSocket completion and polling recovery through the same
/// invalidation. A warm status check alone need not reload the graph.
export function setReportChangeSink(sink: () => void) {
  layerChanged = sink;
}

let timer: ReturnType<typeof setTimeout> | undefined;

function stop() {
  clearTimeout(timer);
  controller?.abort();
  controller = undefined;
}

function finish(error?: unknown) {
  stop();
  for (const waiter of waiters) {
    if (error) waiter.reject(error);
    else waiter.resolve();
  }
  waiters.clear();
}

/// A toggle invalidates even an already displayed snapshot. Completing a
/// scan wakes readers of that scan without restarting their requests.
export function reportEvent(state: unknown, broadcast = true) {
  if (state !== "disabled" && state !== "idle" && state !== "failed" && state !== "ready") return;
  const refresh = (state === "ready" && (broadcast || pendingLayer))
    || (state === "disabled" && codeReport.phase !== "disabled");
  if (state === "ready" || state === "disabled") pendingLayer = false;
  codeReport.phase = state;
  codeReport.processed = 0;
  codeReport.total = 0;
  if ((state === "idle" && broadcast) || (state === "disabled" && refresh)) codeReport.settings++;
  if (refresh) layerChanged?.();
  if (state === "idle") {
    if (waiters.size) void poll(true);
  } else if (state === "disabled") finish(new ApiError(409, "Code reports are disabled"));
  else if (state === "failed") finish(new Error("Code report unavailable"));
  else finish();
}

async function poll(retry: boolean) {
  stop();
  const next = controller = new AbortController();
  try {
    const status = await request<Status>("GET", "/api/index/reports/state?prepare=true&retry=" + retry, undefined, next.signal);
    if (next.signal.aborted) return;
    if (status.state !== "building") {
      if (!["disabled", "ready", "failed"].includes(status.state)) throw new Error("Unexpected code report status");
      reportEvent(status.state, false);
      return;
    }
    pendingLayer = true;
    codeReport.phase = "building";
    codeReport.processed = status.processed;
    codeReport.total = status.total;
    timer = setTimeout(() => void poll(false), 750);
  } catch (error) {
    if (!next.signal.aborted) {
      codeReport.phase = "failed";
      finish(error);
    }
  }
}

/// Share one poll loop across the window. It also completes on a lost
/// WebSocket notification. A fresh reader verifies the server's state
/// even if the last workspace or policy already had a ready report.
export function prepareReport(signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    signal?.throwIfAborted();
    const detach = () => signal?.removeEventListener("abort", abort);
    const waiter: Waiter = {
      resolve: () => { detach(); resolve(); },
      reject: (error) => { detach(); reject(error); },
    };
    const abort = () => {
      waiters.delete(waiter);
      reject(signal?.reason);
      if (!waiters.size) {
        stop();
        if (codeReport.phase === "building") codeReport.phase = "idle";
      }
    };
    signal?.addEventListener("abort", abort, { once: true });
    waiters.add(waiter);
    if (waiters.size === 1) void poll(true);
  });
}
