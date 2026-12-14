import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { codeReport, prepareReport, reportEvent, reportProgress, setReportChangeSink } from "./codeReport.svelte";
import { request } from "../api/transport";

vi.mock("../api/transport", () => ({ request: vi.fn() }));
const read = vi.mocked(request);

beforeEach(() => {
  vi.useFakeTimers();
  read.mockReset();
  reportEvent("idle");
});
afterEach(() => {
  vi.useRealTimers();
});

test("a directory and graph share the scan and a completion wakes both", async () => {
  read.mockResolvedValue({ state: "building", processed: 37, total: 45 });
  const a = prepareReport();
  const b = prepareReport();
  await vi.advanceTimersByTimeAsync(0);
  expect(read).toHaveBeenCalledTimes(1);
  expect(reportProgress()).toContain("37/45");
  reportEvent("ready");
  await Promise.all([a, b]);
  expect(vi.getTimerCount()).toBe(0);
});

test("cancelling one reader keeps polling for the other across a missed notification", async () => {
  const changed = vi.fn();
  setReportChangeSink(changed);
  read.mockResolvedValueOnce({ state: "building" }).mockResolvedValueOnce({ state: "ready" });
  const controller = new AbortController();
  const a = prepareReport(controller.signal);
  const b = prepareReport();
  controller.abort();
  await expect(a).rejects.toMatchObject({ name: "AbortError" });
  await vi.advanceTimersByTimeAsync(750);
  await b;
  expect(codeReport.phase).toBe("ready");
  expect(read).toHaveBeenCalledTimes(2);
  expect(read.mock.calls[1][1]).toContain("retry=false");
  expect(changed).toHaveBeenCalledTimes(1);
  read.mockResolvedValueOnce({ state: "ready" });
  await prepareReport();
  expect(changed).toHaveBeenCalledTimes(1);
});

test("losing the final reader aborts the request and ignores late progress", async () => {
  read.mockResolvedValue({ state: "building" });
  const controller = new AbortController();
  const wait = prepareReport(controller.signal);
  controller.abort();
  await expect(wait).rejects.toMatchObject({ name: "AbortError" });
  expect(read.mock.calls[0][3]?.aborted).toBe(true);
  expect(vi.getTimerCount()).toBe(0);
});

test("disabled and failed are distinct and a new reader can retry", async () => {
  read.mockResolvedValueOnce({ state: "disabled" }).mockResolvedValueOnce({ state: "failed" })
    .mockResolvedValueOnce({ state: "ready" });
  await expect(prepareReport()).rejects.toMatchObject({ status: 409 });
  await expect(prepareReport()).rejects.toThrow("unavailable");
  await prepareReport();
  expect(codeReport.phase).toBe("ready");
});
