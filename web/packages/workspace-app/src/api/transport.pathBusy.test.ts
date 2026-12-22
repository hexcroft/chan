// @vitest-environment jsdom
//
// A request the server refuses because another operation holds the path: 503 with `{"code":"path_busy"}` and `Retry-After: 1`. The transport rejects with an `ApiError` that carries the status, the server's sentence, the code and the server's delay, a mutation's refusal included, which is a refusal and not an outcome in doubt, and it sends the request once: nothing sends it again, however long the page waits.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { json, recordRequests, stopRecordingRequests, type RecordedRequest } from "../__tests__/fetch";
import { ApiError, apiErrorCode, UncertainOutcomeError } from "./errors";
import { request, requestMutation } from "./transport";

let requests: RecordedRequest[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  requests = recordRequests(() => json({ error: "path busy", code: "path_busy" }, { status: 503, headers: { "retry-after": "1" } }));
});

afterEach(() => {
  stopRecordingRequests();
  vi.useRealTimers();
});

/// What the call rejected with, read as the page reads a refusal.
async function refusal(call: () => Promise<unknown>) {
  const error = await call().then(() => null, (e: unknown) => e);
  await vi.advanceTimersByTimeAsync(30_000);
  return {
    apiError: error instanceof ApiError,
    uncertain: error instanceof UncertainOutcomeError,
    status: error instanceof ApiError ? error.status : null,
    message: error instanceof Error ? error.message : null,
    code: apiErrorCode(error),
    retryAfterSeconds: error instanceof ApiError ? error.retryAfterSeconds : undefined,
    sent: requests.map((r) => `${r.method} ${r.path}`),
  };
}

const REFUSED = { apiError: true, uncertain: false, status: 503, message: "path busy", code: "path_busy", retryAfterSeconds: 1 };

describe("a 503 path_busy refusal, through the transport", () => {
  test("of a request: an ApiError with the code and the server's delay, sent once", async () => {
    expect(await refusal(() => request("GET", "/api/fs/notes/a.md"))).toEqual({ ...REFUSED, sent: ["GET /api/fs/notes/a.md"] });
  });

  test("of a mutation: an ApiError with the code and the server's delay, not an outcome in doubt, sent once", async () => {
    expect(await refusal(() => requestMutation("POST", "/api/move", { from: "notes/a.md", to: "notes/b.md" }))).toEqual({ ...REFUSED, sent: ["POST /api/move"] });
  });
});
