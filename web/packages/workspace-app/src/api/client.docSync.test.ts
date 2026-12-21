// @vitest-environment jsdom
//
// The document sync exchange: one POST of the caller's JSON to the sync
// route, with the bearer, holder and gateway CSRF headers every mutation
// carries, answering every status with its body for the caller to read.
// Only a failed request or the caller's abort rejects, and nothing retries
// or times out on the caller's behalf.

import { afterEach, describe, expect, test, vi } from "vitest";
import { api } from "./client";
import { json, recordRequests, stopRecordingRequests } from "../__tests__/fetch";
import { setFetchImpl } from "./transport";

const BODY = { path: "notes/a.md", w: "w-1", client: "c1", flush: true };

afterEach(() => {
  stopRecordingRequests();
  vi.useRealTimers();
  // `Secure` is required: jsdom rejects a `__Host-` cookie set without it.
  document.cookie = "__Host-devserver_csrf=; Max-Age=0; path=/; Secure";
  window.history.replaceState(null, "", "/");
});

/// A fetch that settles only when the caller's signal aborts, as the
/// browser's does.
function hangingFetch(): void {
  setFetchImpl((_input, init) => new Promise<Response>((_resolve, reject) => {
    const signal = init?.signal;
    if (signal?.aborted) reject(signal.reason);
    signal?.addEventListener("abort", () => reject(signal.reason));
  }));
}

describe("api.docSync", () => {
  test.each([200, 400, 404, 503])("a %i answer comes back with its JSON body, from one request", async (status) => {
    const answer = status === 200 ? { frames: [{ type: "hello", caps: ["durable-ack", "lineage"] }] } : { error: `no ${status}` };
    const requests = recordRequests(() => json(answer, { status }));

    await expect(api.docSync(BODY)).resolves.toEqual({ status, body: answer });

    expect(requests).toHaveLength(1);
    expect(requests[0]).toMatchObject({ method: "POST", path: "/api/doc/sync", body: BODY });
    expect([...requests[0]!.query]).toEqual([]);
  });

  test.each([200, 400, 404, 503])("a %i answer whose body is not JSON comes back with no body", async (status) => {
    recordRequests(() => new Response("<html>Bad gateway</html>", { status, headers: { "content-type": "text/html" } }));

    await expect(api.docSync(BODY)).resolves.toEqual({ status, body: undefined });
  });

  test("an empty answer comes back with no body", async () => {
    recordRequests(() => new Response(null, { status: 204 }));

    await expect(api.docSync(BODY)).resolves.toEqual({ status: 204, body: undefined });
  });

  test("the request is JSON with the holder and the gateway CSRF mirror", async () => {
    window.history.replaceState(null, "", "/?h=tag_1");
    document.cookie = "__Host-devserver_csrf=csrf-token; path=/; Secure";
    const requests = recordRequests(() => json({ frames: [] }));

    await api.docSync(BODY);

    const headers = requests[0]!.headers;
    expect(headers.get("content-type")).toBe("application/json");
    expect(headers.get("x-chan-holder")).toBe("tag_1");
    expect(headers.get("x-chan-csrf")).toBe("csrf-token");
  });

  test("the request carries the page's bearer", async () => {
    const saved = sessionStorage.getItem("chan.token");
    sessionStorage.setItem("chan.token", "bearer-1");
    vi.resetModules();
    try {
      const client = await import("./client");
      const fetchFixture = await import("../__tests__/fetch");
      const requests = fetchFixture.recordRequests(() => fetchFixture.json({ frames: [] }));
      try {
        await client.api.docSync(BODY);
      } finally {
        fetchFixture.stopRecordingRequests();
      }
      expect(requests[0]!.headers.get("authorization")).toBe("Bearer bearer-1");
    } finally {
      if (saved === null) sessionStorage.removeItem("chan.token");
      else sessionStorage.setItem("chan.token", saved);
      vi.resetModules();
    }
  });

  test("the caller's abort rejects, before or after the request is sent", async () => {
    hangingFetch();
    const early = new AbortController();
    early.abort();
    await expect(api.docSync(BODY, early.signal)).rejects.toMatchObject({ name: "AbortError" });

    const late = new AbortController();
    const pending = api.docSync(BODY, late.signal);
    late.abort();
    await expect(pending).rejects.toMatchObject({ name: "AbortError" });
  });

  test("a failed request rejects with its error", async () => {
    const failure = new TypeError("Failed to fetch");
    setFetchImpl(() => Promise.reject(failure));

    await expect(api.docSync(BODY)).rejects.toBe(failure);
  });

  test("an answer slower than the client's request deadline still arrives", async () => {
    vi.useFakeTimers();
    let answer: (r: Response) => void = () => {};
    setFetchImpl((_input, init) => new Promise<Response>((resolve, reject) => {
      answer = resolve;
      init?.signal?.addEventListener("abort", () => reject(init.signal!.reason));
    }));
    const settled = vi.fn();

    const pending = api.docSync(BODY).then(settled, settled);
    await vi.advanceTimersByTimeAsync(120_000);
    expect(settled).not.toHaveBeenCalled();

    answer(json({ frames: [] }));
    await pending;
    expect(settled).toHaveBeenCalledWith({ status: 200, body: { frames: [] } });
  });
});
