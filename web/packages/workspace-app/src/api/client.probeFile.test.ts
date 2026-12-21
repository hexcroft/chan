// @vitest-environment jsdom
//
// The file probe: a GET of the file route whose status alone answers. 404 is
// gone, 2xx is there, and every other status or a failed request is not
// known either way; the probe never rejects and leaves the body unread.

import { afterEach, describe, expect, test } from "vitest";
import { api } from "./client";
import { json, recordRequests, stopRecordingRequests } from "../__tests__/fetch";
import { draftClientPath } from "./fileIdentity";
import { setFetchImpl } from "./transport";

afterEach(stopRecordingRequests);

describe("api.probeFile", () => {
  test.each([
    [200, "present"],
    [206, "present"],
    [404, "absent"],
    [500, "unknown"],
    [503, "unknown"],
    [403, "unknown"],
    [400, "unknown"],
  ] as const)("a %i answer is %s", async (status, expected) => {
    const requests = recordRequests(() => json({ error: "x" }, { status }));

    await expect(api.probeFile("notes/a b.md")).resolves.toBe(expected);

    expect(requests).toMatchObject([{ method: "GET", path: "/api/fs/notes/a%20b.md" }]);
    expect([...requests[0]!.query]).toEqual([]);
  });

  test("a failed request is unknown", async () => {
    setFetchImpl(() => Promise.reject(new TypeError("Failed to fetch")));

    await expect(api.probeFile("notes/a.md")).resolves.toBe("unknown");
  });

  test("an aborted probe is unknown", async () => {
    setFetchImpl((_input, init) => (init?.signal?.aborted ? Promise.reject(init.signal.reason) : Promise.resolve(json({}))));
    const ctl = new AbortController();
    ctl.abort();

    await expect(api.probeFile("notes/a.md", ctl.signal)).resolves.toBe("unknown");
  });

  test("the body is cancelled, not read", async () => {
    let pulled = 0;
    let cancelled = false;
    recordRequests(() => new Response(new ReadableStream<Uint8Array>({
      pull(controller) {
        pulled += 1;
        if (pulled > 64) controller.close();
        else controller.enqueue(new Uint8Array(1024));
      },
      cancel() {
        cancelled = true;
      },
    })));

    await expect(api.probeFile("notes/big.md")).resolves.toBe("present");
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(cancelled).toBe(true);
    expect(pulled).toBeLessThan(64);
  });

  test("a draft is probed at its own route", async () => {
    const requests = recordRequests(() => json({}));

    await expect(api.probeFile(draftClientPath({ path: "untitled/draft.md", draft_id: "v1:abc" }))).resolves.toBe("present");

    expect(requests).toMatchObject([{ method: "GET", path: "/api/fs/untitled/draft.md" }]);
    expect(Object.fromEntries(requests[0]!.query)).toEqual({ root: "draft", draft_id: "v1:abc" });
  });
});
