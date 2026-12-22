// @vitest-environment jsdom
//
// The page's calls that a path another operation holds refuses: 503 with `{"code":"path_busy"}` and `Retry-After: 1`. Each call rejects with an `ApiError` that carries the code, and the server's delay where the call reads the response's headers; none sends its request again, the draft lifecycle calls included, which send theirs again only while the server says the draft is busy (`draft_busy`).

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { json, recordRequests, stopRecordingRequests, type RecordedRequest } from "../__tests__/fetch";
import { api } from "./client";
import { ApiError, apiErrorCode } from "./errors";
import { draftClientPath } from "./fileIdentity";
import { setXhrFactory } from "./transport";

const DRAFT = draftClientPath({ path: "untitled/draft.md", draft_id: "v1:abc" });
const BUSY_BODY = { error: "path busy", code: "path_busy" };

function pathBusy(): Response {
  return json(BUSY_BODY, { status: 503, headers: { "retry-after": "1" } });
}

let requests: RecordedRequest[] = [];

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  stopRecordingRequests();
  setXhrFactory(null);
  vi.useRealTimers();
});

/// What `call` rejected with once the page has waited well past the server's delay, and the requests it sent.
async function outcome(call: () => Promise<unknown>) {
  const settled = call().then(() => null, (e: unknown) => e);
  await vi.advanceTimersByTimeAsync(30_000);
  const error = await settled;
  return {
    status: error instanceof ApiError ? error.status : null,
    code: apiErrorCode(error),
    retryAfterSeconds: error instanceof ApiError ? error.retryAfterSeconds : undefined,
    sent: requests.map((r) => `${r.method} ${r.path}`),
  };
}

describe("a 503 path_busy refusal of the page's calls", () => {
  test.each([
    ["a write", () => api.write("notes/a.md", "text", "100"), "PUT /api/fs/notes/a.md"],
    ["a create", () => api.create("notes/a.md", false, "text"), "POST /api/fs"],
    ["an empty-only delete", () => api.remove("notes/a.md", { ifEmpty: true }), "DELETE /api/fs/notes/a.md"],
    ["a move", () => api.move("notes/a.md", "notes/b.md"), "POST /api/move"],
    ["a transfer", () => api.fsTransfer("move", ["notes/a.md"], "inbox"), "POST /api/fs/transfer"],
    ["a draft's promotion", () => api.promoteDraft(DRAFT, "notes/report.md"), "POST /api/drafts/promote"],
    ["a draft's discard", () => api.discardDraft(DRAFT), "POST /api/drafts/discard"],
  ] as const)("of %s: an ApiError with the code and the server's delay, sent once", async (_name, call, sent) => {
    requests = recordRequests(pathBusy);

    expect(await outcome(call)).toEqual({ status: 503, code: "path_busy", retryAfterSeconds: 1, sent: [sent] });
  });

  test("of a replacing upload: an ApiError with the code, sent once", async () => {
    const sent: string[] = [];
    setXhrFactory(() => {
      const xhr = {
        status: 0,
        statusText: "",
        responseText: "",
        upload: { onprogress: null },
        onload: null as (() => void) | null,
        onerror: null,
        onabort: null,
        onloadend: null as (() => void) | null,
        open(method: string, url: string) {
          sent.push(`${method} ${new URL(url, window.location.href).pathname}`);
        },
        setRequestHeader() {},
        getResponseHeader: (name: string) => (name.toLowerCase() === "retry-after" ? "1" : null),
        send() {
          this.status = 503;
          this.statusText = "Service Unavailable";
          this.responseText = JSON.stringify(BUSY_BODY);
          queueMicrotask(() => {
            this.onload?.();
            this.onloadend?.();
          });
        },
        abort() {},
      };
      return xhr as unknown as XMLHttpRequest;
    });
    const settled = api.replaceFile(new File(["text"], "a.md"), "notes/a.md").then(() => null, (e: unknown) => e);
    await vi.advanceTimersByTimeAsync(30_000);
    const error = await settled;

    expect({ status: error instanceof ApiError ? error.status : null, code: apiErrorCode(error), sent }).toEqual({ status: 503, code: "path_busy", sent: ["POST /api/fs/upload"] });
  });

  test("of a draft's promotion is not the draft lifecycle's busy: a draft_busy refusal of the same call is sent again after the server's delay", async () => {
    let answered = 0;
    requests = recordRequests(() => {
      answered += 1;
      return answered === 1
        ? json({ error: "draft `untitled` is busy", code: "draft_busy", name: "untitled" }, { status: 503, headers: { "retry-after": "1" } })
        : json({ path: "notes/report.md", name: "untitled", mode: "file", target: "notes/report.md", primary: { root: "workspace", path: "notes/report.md" } });
    });
    const promoted = api.promoteDraft(DRAFT, "notes/report.md");
    await vi.advanceTimersByTimeAsync(999);
    const beforeDelay = requests.length;
    await vi.advanceTimersByTimeAsync(1);

    expect({ beforeDelay, path: (await promoted).path, sent: requests.map((r) => `${r.method} ${r.path}`) }).toEqual({
      beforeDelay: 1,
      path: "notes/report.md",
      sent: ["POST /api/drafts/promote", "POST /api/drafts/promote"],
    });
  });
});
