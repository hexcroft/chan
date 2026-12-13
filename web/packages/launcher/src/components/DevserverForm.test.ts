// The devserver form on desktop: moving an existing tokened row to another
// origin (scheme, host, or port) without pasting a new token or an explicit
// `?t=` clear refuses to submit and asks for the new devserver's token.
import { describe, it, expect, afterEach, vi } from "vitest";
import { mount, unmount, flushSync, tick } from "svelte";
import DevserverForm from "./DevserverForm.svelte";
import type { DevserverEntry } from "../api/library";

vi.mock("../state/capabilities", () => ({
  readOnly: false,
  canMutateRegistry: true,
  hasDesktopBridge: true,
  selfManagedWindows: false,
  hostOs: "linux",
  isIOS: false,
  isMobile: false,
  isMobileAppShell: false,
}));

const saved = vi.hoisted(() => ({ calls: [] as unknown[][] }));
vi.mock("../state/library.svelte", () => ({
  saveDevserver: async (...args: unknown[]) => {
    saved.calls.push(args);
    return "ds-1";
  },
}));

let app: Record<string, unknown> | null = null;

function makeEntry(overrides: Partial<DevserverEntry> = {}): DevserverEntry {
  return {
    id: "ds-1",
    url: "http://127.0.0.1:8787",
    host: "127.0.0.1",
    port: 8787,
    label: "box",
    script: "",
    status: "disconnected",
    has_token: true,
    auto_hide_control: false,
    ...overrides,
  } as unknown as DevserverEntry;
}

function mountForm(editing: DevserverEntry | null = null): { onsaved: ReturnType<typeof vi.fn> } {
  const onsaved = vi.fn();
  app = mount(DevserverForm, { target: document.body, props: { editing, onsaved } });
  flushSync();
  return { onsaved };
}

function type(input: HTMLInputElement, value: string): void {
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

function nameInput(): HTMLInputElement {
  return [...document.querySelectorAll<HTMLInputElement>(".devserver-form input[type='text']")][0];
}

function addressInput(): HTMLInputElement {
  return [...document.querySelectorAll<HTMLInputElement>(".devserver-form input[type='text']")][1];
}

async function submit(): Promise<void> {
  document.querySelector<HTMLButtonElement>(".form-footer .btn.primary")!.click();
  await tick();
  await tick();
  flushSync();
}

afterEach(() => {
  if (app) unmount(app);
  app = null;
  document.body.innerHTML = "";
  saved.calls = [];
});

describe("the devserver form on desktop", () => {
  it("submits same-origin label and path edits with a stored token and no pasted token", async () => {
    const { onsaved } = mountForm(
      makeEntry({ url: "https://box.example.com", host: "box.example.com", port: 443, has_token: true }),
    );
    type(nameInput(), "renamed");
    type(addressInput(), "https://box.example.com:443/sub/path");
    await submit();
    expect(document.querySelector(".devserver-form .error")).toBeNull();
    expect(saved.calls).toHaveLength(1);
    expect(saved.calls[0][0]).toMatchObject({
      host: "box.example.com",
      port: 443,
      label: "renamed",
      token: undefined,
      clear_token: undefined,
    });
    expect(saved.calls[0][1]).toBe("ds-1");
    expect(onsaved).toHaveBeenCalledWith("ds-1");
  });

  it("refuses moving a tokened row to another scheme, host, or port without a token", async () => {
    for (const nextAddress of [
      "https://127.0.0.1:8787",
      "http://10.0.0.2:8787",
      "http://127.0.0.1:9000",
      "127.0.0.1:9000",
    ]) {
      const { onsaved } = mountForm(makeEntry({ has_token: true }));
      type(addressInput(), nextAddress);
      await submit();
      const error = document.querySelector(".devserver-form .error")?.textContent ?? "";
      expect(error).toContain("http://host:port?t=<token>");
      expect(error).toContain("http://host:port?t=");
      expect(saved.calls).toHaveLength(0);
      expect(onsaved).not.toHaveBeenCalled();
      if (app) unmount(app);
      app = null;
      document.body.innerHTML = "";
    }
  });

  it("submits a moved address when a replacement token is pasted", async () => {
    for (const nextAddress of [
      "http://127.0.0.1:9000/?t=newtok",
      "http://127.0.0.1:9000?t=newtok",
    ]) {
      const { onsaved } = mountForm(makeEntry({ has_token: true }));
      type(addressInput(), nextAddress);
      await submit();
      expect(document.querySelector(".devserver-form .error")).toBeNull();
      expect(saved.calls).toHaveLength(1);
      expect(saved.calls[0][0]).toMatchObject({
        host: "127.0.0.1",
        port: 9000,
        token: "newtok",
        clear_token: undefined,
      });
      expect(onsaved).toHaveBeenCalledWith("ds-1");
      if (app) unmount(app);
      app = null;
      document.body.innerHTML = "";
      saved.calls = [];
    }
  });

  it("submits a moved address with clear_token when an explicit empty ?t= is provided", async () => {
    for (const nextAddress of [
      "http://127.0.0.1:9000/?t=",
      "http://127.0.0.1:9000?t=",
    ]) {
      const { onsaved } = mountForm(makeEntry({ has_token: true }));
      type(addressInput(), nextAddress);
      await submit();
      expect(document.querySelector(".devserver-form .error")).toBeNull();
      expect(saved.calls).toHaveLength(1);
      expect(saved.calls[0][0]).toMatchObject({
        host: "127.0.0.1",
        port: 9000,
        token: undefined,
        clear_token: true,
      });
      expect(onsaved).toHaveBeenCalledWith("ds-1");
      if (app) unmount(app);
      app = null;
      document.body.innerHTML = "";
      saved.calls = [];
    }
  });

  it("moves a tokenless desktop row to another origin without requiring a token", async () => {
    const { onsaved } = mountForm(makeEntry({ has_token: false }));
    type(addressInput(), "http://10.0.0.2:9000");
    await submit();
    expect(document.querySelector(".devserver-form .error")).toBeNull();
    expect(saved.calls).toHaveLength(1);
    expect(saved.calls[0][0]).toMatchObject({
      host: "10.0.0.2",
      port: 9000,
      token: undefined,
      clear_token: undefined,
    });
    expect(onsaved).toHaveBeenCalledWith("ds-1");
  });
});
