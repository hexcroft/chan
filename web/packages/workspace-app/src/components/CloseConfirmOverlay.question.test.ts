// @vitest-environment jsdom
//
// The close prompt over the close controller on a desktop with the close
// preflight. With nothing at risk the window's question is the older
// prompt: Hide, Close, Detach on a tmux window, and Cancel (focused). With
// edits at risk it names the tabs, says why Keep is withheld when it is,
// and offers Keep editing (focused, and Escape's answer), Keep on this
// device and close, Hide, and Close without these edits, as each row of the
// desktop's decision allows. The host's question is answered through the
// host. The last shown window's prompt counts the sessions a quit ends. A
// save of a tab already running when the close begins is waited on within
// the drain's budget: one that ends by then leaves its tab out, and a
// question shown while it still runs names the tab and says that the save
// may still complete. A cover appearing over a question keeps editing
// (cancels the host's). What had the keyboard gets it back when the prompt
// goes. A close whose outcome nobody knows leaves a notice that offers each
// at-risk tab's text to copy or download, read when clicked, and never
// leads back to editing; the controller's status line dismisses.
//
// A fake desktop answers each invoke; the real tabs, recovery copies,
// close state and controller run on one simulated page.

import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";

import { fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab, Tab } from "../state/tabs.svelte";

type Controller = typeof import("../state/closePreflight.svelte");
type Confirm = typeof import("../state/closeConfirm.svelte");
type CloseStateModule = typeof import("../state/closeState.svelte");
type Store = typeof import("../state/store.svelte");
type Barrier = typeof import("../state/closeBarrier.svelte");

const SAVED = "saved\n";

let manager: FakeLockManager;
let host: FakeHost;
let writeFault: ((key: string) => DOMException | undefined) | null = null;
let unmountOverlay: (() => void) | null = null;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  writeFault = null;
  const realSet = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    const fault = writeFault?.(key);
    if (fault !== undefined) throw fault;
    realSet.call(this, key, value);
  });
});

afterEach(async () => {
  unmountOverlay?.();
  unmountOverlay = null;
  const cp = (await import("../state/closePreflight.svelte")) as Controller;
  cp.resetClosePreflightForTests();
  const state = (await import("../state/closeState.svelte")) as CloseStateModule;
  state.setKeepPolicyForTests(null);
  const store = (await import("../state/store.svelte")) as Store;
  store.ui.disconnectBlocking = false;
  host?.remove();
  closePages();
  document.body.replaceChildren();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface Booted {
  p: Page;
  cp: Controller;
  confirm: Confirm;
  state: CloseStateModule;
  store: Store;
  barrier: Barrier;
  target: HTMLElement;
}

let nextDecision = 1;

function decision(over: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: `dec-${nextDecision++}`,
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "departing",
    ...over,
  };
}

type TabSpec = (p: Page, i: number) => Tab;

/// A file tab with `content` against the saved text: unsaved, so at risk,
/// unless the two are equal.
function file(content = "unsaved one"): TabSpec {
  return (p, i) => p.harness.fileTab({ id: `t${i + 1}`, path: `notes/n${i + 1}.md`, content, saved: SAVED }) as FileTab;
}

const clean = file(SAVED);

/// A tmux pane's terminal.
const tmux: TabSpec = (p) => p.harness.terminalTab({ id: "tmux", terminalSessionId: "tmux-shell", tmuxPane: { connection: 3, pane: "%1" } }) as Tab;

/// One page with `tabs`, a desktop with the close preflight answering
/// `decisionOver`, the controller started, and the prompt mounted.
async function boot(tabs: TabSpec[] = [file()], decisionOver: Record<string, unknown> = {}): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout(tabs.map((make, i) => make(p, i)));
  p.flush();
  host = fakeHost();
  host.answer("prepare_window_close", () => decision(decisionOver));
  const cp = (await import("../state/closePreflight.svelte")) as Controller;
  const confirm = (await import("../state/closeConfirm.svelte")) as Confirm;
  const state = (await import("../state/closeState.svelte")) as CloseStateModule;
  const store = (await import("../state/store.svelte")) as Store;
  const barrier = (await import("../state/closeBarrier.svelte")) as Barrier;
  const { default: Overlay } = await import("./CloseConfirmOverlay.svelte");
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  const target = document.body.appendChild(document.createElement("div"));
  const view = p.svelte.mount(Overlay, { target });
  unmountOverlay = () => void p.svelte.unmount(view);
  p.flush();
  return { p, cp, confirm, state, store, barrier, target };
}

async function settled(b: Booted): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
  b.p.flush();
}

/// The title bar's close, asked through the page's own entry, up to its
/// question.
async function redDot(b: Booted): Promise<void> {
  void b.confirm.uiCloseConfirm();
  await settled(b);
}

function labels(b: Booted): string[] {
  return [...b.target.querySelectorAll<HTMLButtonElement>(".actions button")].map((x) => x.textContent!.trim());
}

function button(b: Booted, label: string): HTMLButtonElement | undefined {
  return [...b.target.querySelectorAll<HTMLButtonElement>("button")].find((x) => x.textContent?.trim() === label);
}

function text(b: Booted, selector: string): string | null {
  return b.target.querySelector(selector)?.textContent?.replace(/\s+/g, " ").trim() ?? null;
}

function tabNames(b: Booted): string[] {
  return [...b.target.querySelectorAll(".edit-tabs li")].map((x) => x.textContent!.trim());
}

function press(b: Booted, key: string, init: KeyboardEventInit = {}): void {
  const at = (document.activeElement as HTMLElement | null) ?? b.target;
  at.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...init }));
}

function closes(): Array<boolean | undefined> {
  return host.sent("answer_window_close").map((a) => (a as { close?: boolean }).close);
}

const storageFull = (key: string) => (key.startsWith("chan:recovery:") ? new DOMException("full", "QuotaExceededError") : undefined);

describe("the window's question with nothing at risk", () => {
  test.each([
    {
      shape: "a window that is not the last shown",
      tabs: [clean],
      over: {},
      title: "close this window?",
      subline: "Hide it to keep its tabs and terminals warm, or close to discard",
      buttons: ["Hide", "Close", "Cancel"],
    },
    {
      shape: "the last shown window, which counts the sessions a quit ends",
      tabs: [clean],
      over: { last_shown: true, other_sessions: 3 },
      title: "Close this window and quit chan?",
      subline: "This is chan's last shown window. Closing it quits chan and ends 3 other live terminal sessions owned by this app.",
      buttons: ["Hide", "Close and Quit", "Cancel"],
    },
    {
      shape: "a tmux window",
      tabs: [clean, tmux],
      over: { hide_consequence: "hidden_live" },
      title: "close this window?",
      subline: "Hide keeps the tmux window running, Close kills it, Detach drops the whole tmux connection and leaves tmux running",
      buttons: ["Hide", "Close", "Detach", "Cancel"],
    },
  ])("is the older prompt on $shape: no tabs named, Cancel focused", async ({ tabs, over, title, subline, buttons }) => {
    const b = await boot(tabs, over);
    await redDot(b);

    expect({
      title: text(b, ".card .title"),
      subline: text(b, ".card .subline"),
      buttons: labels(b),
      edits: b.target.querySelector(".edits"),
      focused: document.activeElement?.textContent?.trim(),
    }).toEqual({ title, subline, buttons, edits: null, focused: "Cancel" });
  });

  test("Escape answers Cancel: the desktop hears no close and the prompt goes", async () => {
    const b = await boot([clean]);
    await redDot(b);
    press(b, "Escape");
    await settled(b);

    expect({ closes: closes(), prompt: b.target.querySelector('[role="alertdialog"]') }).toEqual({ closes: [false], prompt: null });
  });
});

describe("the window's question with edits at risk", () => {
  type Row = {
    row: string;
    tabs?: TabSpec[];
    over?: Record<string, unknown>;
    before?: (b: Booted) => void;
    title?: string;
    sentence: string | null;
    buttons: string[];
  };
  const rows: Row[] = [
    {
      row: "every copy kept and the platform allowing Keep: Keep, and a Hide that buries",
      sentence: null,
      buttons: ["Keep editing", "Keep on this device and close", "Hide", "Close without these edits"],
    },
    {
      row: "a copy that could not be kept: no Keep, no burial Hide, and why",
      before: (b) => {
        localStorage.clear();
        writeFault = storageFull;
        void b;
      },
      sentence: "Recovery copy not kept: this device's storage is full.",
      buttons: ["Keep editing", "Close without these edits"],
    },
    {
      row: "the platform withholding Keep: no Keep, no burial Hide, and the policy sentence",
      before: (b) => b.state.setKeepPolicyForTests({ [b.state.currentKeepPlatform()]: false }),
      sentence: "Keeping edits on this device is not available on this platform yet.",
      buttons: ["Keep editing", "Close without these edits"],
    },
    {
      row: "a Hide that leaves the page alive, offered though Keep is withheld",
      over: { hide_consequence: "kept_open" },
      before: (b) => b.state.setKeepPolicyForTests({ [b.state.currentKeepPlatform()]: false }),
      sentence: "Keeping edits on this device is not available on this platform yet.",
      buttons: ["Keep editing", "Hide", "Close without these edits"],
    },
    {
      row: "the last shown window: its discard quits",
      over: { last_shown: true },
      title: "Close this window and quit chan?",
      sentence: null,
      buttons: ["Keep editing", "Keep on this device and close", "Hide", "Close without these edits and Quit"],
    },
    {
      row: "a control terminal on a tmux window: Close, a detaching Hide and Detach are plain actions, with no Keep",
      tabs: [file(), tmux],
      over: { close_redirects_to_host: true, hide_consequence: "detach_tmux" },
      sentence: null,
      buttons: ["Keep editing", "Hide", "Close", "Detach"],
    },
  ];

  test.each(rows)("$row", async ({ tabs, over, before, title, sentence, buttons }) => {
    const b = await boot(tabs ?? [file()], over ?? {});
    before?.(b);
    await redDot(b);

    expect({
      title: text(b, ".card .title"),
      tabs: tabNames(b),
      sentence: text(b, ".card .sentence"),
      buttons: labels(b),
      focused: document.activeElement?.textContent?.trim(),
    }).toEqual({ title: title ?? "close this window?", tabs: ["n1.md"], sentence, buttons, focused: "Keep editing" });
  });

  test("Escape answers Keep editing: the desktop hears no close, nothing freezes, and the prompt goes", async () => {
    const b = await boot();
    await redDot(b);
    press(b, "Escape");
    await settled(b);

    expect({
      closes: closes(),
      frozen: b.barrier.isPageFrozen(),
      prompt: b.target.querySelector('[role="alertdialog"]'),
    }).toEqual({ closes: [false], frozen: false, prompt: null });
  });

  test("Tab and Shift+Tab cycle the question's buttons in order", async () => {
    const b = await boot();
    await redDot(b);
    const seen: string[] = [];
    for (const shift of [false, false, false, false, true]) {
      press(b, "Tab", { shiftKey: shift });
      seen.push(document.activeElement!.textContent!.trim());
    }

    expect(seen).toEqual([
      "Keep on this device and close",
      "Hide",
      "Close without these edits",
      "Keep editing",
      "Close without these edits",
    ]);
  });

  test("Close without these edits is the window's answer: the desktop is asked to close with a discard", async () => {
    const b = await boot();
    host.answer("answer_window_close", () => new Promise(() => {}));
    await redDot(b);
    button(b, "Close without these edits")!.click();
    await settled(b);
    const call = host.sent("answer_window_close")[0] as { close: boolean; finalize?: { intent: string } };

    expect({ close: call.close, intent: call.finalize?.intent, prompt: b.target.querySelector('[role="alertdialog"]') }).toEqual({
      close: true,
      intent: "discard",
      prompt: null,
    });
  });
});

describe("a hide asked for without the prompt", () => {
  test("never shows the question, nor takes the keyboard, when nothing is at risk", async () => {
    const b = await boot([clean], { hide_consequence: "hidden_live" });
    const behind = document.body.appendChild(document.createElement("button"));
    behind.focus();
    const shown: Node[] = [];
    const observer = new MutationObserver((records) => {
      for (const r of records) {
        for (const n of r.addedNodes) {
          if (n instanceof Element && (n.matches('[role="alertdialog"]') || n.querySelector('[role="alertdialog"]'))) shown.push(n);
        }
      }
    });
    observer.observe(b.target, { childList: true, subtree: true });
    void b.confirm.flushAndHideWindow();
    await settled(b);
    observer.disconnect();

    expect({ shown: shown.length, hides: host.sent("hide_window_from_close_confirm").length, focused: document.activeElement }).toEqual({
      shown: 0,
      hides: 1,
      focused: behind,
    });
  });

  test("shows the question when edits are at risk", async () => {
    const b = await boot();
    void b.confirm.flushAndHideWindow();
    await settled(b);

    expect({ tabs: tabNames(b), buttons: labels(b), hides: host.sent("hide_window_from_close_confirm") }).toEqual({
      tabs: ["n1.md"],
      buttons: ["Keep editing", "Keep on this device and close", "Hide", "Close without these edits"],
      hides: [],
    });
  });
});

describe("the keyboard around the question", () => {
  test("what had the keyboard gets it back when the question goes", async () => {
    const b = await boot();
    const behind = document.body.appendChild(document.createElement("button"));
    behind.textContent = "behind";
    behind.focus();
    await redDot(b);
    const during = document.activeElement?.textContent?.trim();
    press(b, "Escape");
    await settled(b);

    expect({ during, after: document.activeElement }).toEqual({ during: "Keep editing", after: behind });
  });

  test("focus that moved elsewhere as the question went stays where it went", async () => {
    const b = await boot();
    const behind = document.body.appendChild(document.createElement("button"));
    const elsewhere = document.body.appendChild(document.createElement("button"));
    behind.focus();
    await redDot(b);
    press(b, "Escape");
    elsewhere.focus();
    await settled(b);

    expect(document.activeElement).toBe(elsewhere);
  });

  test("the question holds the page's keyboard and commands as a dialog does while it shows", async () => {
    const b = await boot();
    const before = b.store.modalDialogOpen();
    await redDot(b);
    const during = b.store.modalDialogOpen();
    press(b, "Escape");
    await settled(b);

    expect({ before, during, after: b.store.modalDialogOpen() }).toEqual({ before: false, during: true, after: false });
  });

  test("an outage edge under the window's question keeps editing", async () => {
    const b = await boot();
    const health = await import("../state/connectionHealth.svelte");
    health.setConnectionWatchStatus("open");
    await redDot(b);
    health.setConnectionWatchStatus("reconnecting");
    await settled(b);

    expect({ closes: closes(), question: b.cp.closeView.question }).toEqual({ closes: [false], question: null });
  });

  test("a question asked again takes the keyboard onto its own default", async () => {
    const b = await boot();
    await redDot(b);
    const keep = button(b, "Keep on this device and close")!;
    keep.focus();
    localStorage.clear();
    writeFault = storageFull;
    keep.click();
    await settled(b);

    expect({ buttons: labels(b), focused: document.activeElement?.textContent?.trim() }).toEqual({
      buttons: ["Keep editing", "Close without these edits"],
      focused: "Keep editing",
    });
  });

  test("a cover appearing over the window's question keeps editing", async () => {
    const b = await boot();
    await redDot(b);
    b.store.ui.disconnectBlocking = true;
    await settled(b);

    expect({ closes: closes(), question: b.cp.closeView.question, prompt: b.target.querySelector('[role="alertdialog"]') }).toEqual({
      closes: [false],
      question: null,
      prompt: null,
    });
  });
});

describe("the host's question", () => {
  async function hostAsks(b: Booted, over: Record<string, unknown> = {}): Promise<void> {
    host.request({
      requestId: "req-1",
      documentId: b.cp.closeDocumentId(),
      action: "hide",
      mode: "interactive",
      drainMs: 2000,
      activeTransfer: "none",
      ...over,
    });
    await settled(b);
  }

  function lastReport(): Record<string, unknown> {
    return host.reports().at(-1)!;
  }

  test("names the tabs under the host's action and answers through the host", async () => {
    const b = await boot();
    await hostAsks(b);
    const shown = {
      title: text(b, ".card .title"),
      tabs: tabNames(b),
      buttons: labels(b),
      focused: document.activeElement?.textContent?.trim(),
    };
    button(b, "Close without these edits")!.click();
    await settled(b);

    expect({ shown, report: [lastReport().phase, lastReport().decision], closes: closes() }).toEqual({
      shown: {
        title: "Hide this window?",
        tabs: ["n1.md"],
        buttons: ["Keep editing", "Keep on this device and close", "Close without these edits"],
        focused: "Keep editing",
      },
      report: ["done", "discard"],
      closes: [],
    });
  });

  test("a transfer with nothing at risk asks Keep open (focused) or Cancel transfer & close, with the transfer sentence", async () => {
    const b = await boot([clean]);
    await hostAsks(b, { action: "close", activeTransfer: "local" });
    const shown = { buttons: labels(b), transfer: text(b, ".card .transfer"), focused: document.activeElement?.textContent?.trim() };
    press(b, "Escape");
    await settled(b);

    expect({ shown, report: [lastReport().phase, lastReport().decision] }).toEqual({
      shown: {
        buttons: ["Keep open", "Cancel transfer & close"],
        transfer: "A transfer is still running in this window.",
        focused: "Keep open",
      },
      report: ["done", "cancel"],
    });
  });

  test("a cover appearing over the host's question cancels it", async () => {
    const b = await boot();
    await hostAsks(b);
    b.store.ui.disconnectBlocking = true;
    await settled(b);

    expect({ report: [lastReport().phase, lastReport().decision], question: b.cp.closeView.question }).toEqual({
      report: ["done", "cancel"],
      question: null,
    });
  });
});

describe("a save still running as the question shows", () => {
  /// A tab with text it has not saved whose classic save the disk answers
  /// when the test says.
  const saving: TabSpec = (p, i) =>
    p.harness.fileTab({ id: `t${i + 1}`, path: `notes/n${i + 1}.md`, content: "typed\n", saved: SAVED, savedMtimeNs: "100" }) as FileTab;

  const asks: Array<[string, (b: Booted) => Promise<void>]> = [
    ["the window's question", (b: Booted) => redDot(b)],
    [
      "the host's question",
      async (b: Booted) => {
        host.request({
          requestId: "req-save",
          documentId: b.cp.closeDocumentId(),
          action: "close",
          mode: "interactive",
          drainMs: 2000,
          activeTransfer: "none",
        });
        await settled(b);
      },
    ],
  ];

  test.each(asks)("%s, shown once the drain's budget ran out with the save still running, names the tab and says the save may still complete", async (_question, ask) => {
    vi.useFakeTimers();
    onTestFinished(() => void vi.useRealTimers());
    const b = await boot([saving]);
    // The save's request is handed to fetch and never answered.
    vi.stubGlobal("crypto", { subtle: { digest: vi.fn(async () => new ArrayBuffer(32)) }, randomUUID: crypto.randomUUID.bind(crypto), getRandomValues: crypto.getRandomValues.bind(crypto) });
    const transport = await import("../api/transport");
    transport.setFetchImpl((_url, init) => init?.method === "PUT" ? new Promise<never>(() => {}) : Promise.resolve(new Response("{}", { status: 200 })));
    onTestFinished(() => {
      transport.setFetchImpl(null);
      vi.unstubAllGlobals();
    });
    void b.p.tabs.saveTab(b.p.harness.readTab("t1")!);
    await ask(b);
    const early = { tabs: tabNames(b), saving: text(b, ".card .save-running") };
    await vi.advanceTimersByTimeAsync(2_000);
    await settled(b);

    expect({ early, tabs: tabNames(b), saving: text(b, ".card .save-running") }).toEqual({
      early: { tabs: [], saving: null },
      tabs: ["n1.md"],
      saving: "A save is still running and may still complete.",
    });
  });

  test.each(asks)("%s waits on a save that ends within the drain's budget, and leaves its tab and the sentence out", async (_question, ask) => {
    vi.useFakeTimers();
    onTestFinished(() => void vi.useRealTimers());
    const b = await boot([saving]);
    const { api } = (await import("../api/client")) as typeof import("../api/client");
    let answer!: (value: Awaited<ReturnType<typeof api.write>>) => void;
    vi.spyOn(api, "write").mockImplementation(() => new Promise((resolve) => (answer = resolve)));
    const saved = b.p.tabs.saveTab(b.p.harness.readTab("t1")!);
    await ask(b);
    await vi.advanceTimersByTimeAsync(500);
    answer({ mtime: 200, mtime_ns: "200000000000" } as Awaited<ReturnType<typeof api.write>>);
    await saved;
    await settled(b);

    expect({ tabs: tabNames(b), saving: text(b, ".card .save-running"), written: b.p.harness.readTab("t1")!.saved }).toEqual({
      tabs: [],
      saving: null,
      written: "typed\n",
    });
  });

  test("a save that ended before the question leaves the sentence out", async () => {
    const b = await boot([saving]);
    const { api } = (await import("../api/client")) as typeof import("../api/client");
    vi.spyOn(api, "write").mockRejectedValue(new Error("disk full"));
    await b.p.tabs.saveTab(b.p.harness.readTab("t1")!).catch(() => {});
    await redDot(b);

    expect({ tabs: tabNames(b), saving: text(b, ".card .save-running") }).toEqual({ tabs: ["n1.md"], saving: null });
  });
});

describe("a close nobody knows the end of", () => {
  async function inert(b: Booted): Promise<void> {
    host.answer("answer_window_close", () => "indeterminate");
    await redDot(b);
    button(b, "Keep on this device and close")!.click();
    await settled(b);
  }

  test("leaves a notice with each at-risk tab's Copy text and Download, and no way back to editing", async () => {
    const b = await boot([file(), clean]);
    await inert(b);
    press(b, "Escape");
    await settled(b);

    expect({
      title: text(b, ".inert-notice .title"),
      tabs: [...b.target.querySelectorAll(".recovery li .name")].map((x) => x.textContent!.trim()),
      actions: [...b.target.querySelectorAll(".recovery li button")].map((x) => x.textContent!.trim()),
      dismiss: [...b.target.querySelectorAll(".inert-notice button")].some((x) => /dismiss|close/i.test(x.getAttribute("aria-label") ?? x.textContent ?? "")),
      phase: b.cp.closeView.phase,
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({
      title: "The app did not say whether this window closed",
      tabs: ["n1.md"],
      actions: ["Copy text", "Download"],
      dismiss: false,
      phase: "inert",
      frozen: true,
    });
  });

  test("Copy text puts the tab's text as it is when clicked on the clipboard, and editing stays off", async () => {
    const b = await boot();
    await inert(b);
    b.p.harness.readTab("t1")!.content = "text arrived after the close";
    button(b, "Copy text")!.click();
    await settled(b);

    expect({
      clipboard: host.sent("write_clipboard_text"),
      note: text(b, ".inert-notice .note"),
      phase: b.cp.closeView.phase,
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({
      clipboard: [{ text: "text arrived after the close" }],
      note: "Copied the text of n1.md.",
      phase: "inert",
      frozen: true,
    });
  });

  test("a copy the clipboard refuses says so on the notice", async () => {
    const b = await boot();
    host.answer("write_clipboard_text", () => {
      throw new Error("the clipboard is not available");
    });
    await inert(b);
    button(b, "Copy text")!.click();
    await settled(b);

    expect(text(b, ".inert-notice .note")).toBe("Could not copy n1.md: the clipboard is not available");
  });

  test("a close that went leaves the same notice while the page stays", async () => {
    const b = await boot();
    host.answer("answer_window_close", () => "closed");
    await redDot(b);
    button(b, "Keep on this device and close")!.click();
    await settled(b);

    expect({
      title: text(b, ".inert-notice .title"),
      tabs: [...b.target.querySelectorAll(".recovery li .name")].map((x) => x.textContent!.trim()),
      phase: b.cp.closeView.phase,
    }).toEqual({ title: "This window is closing", tabs: ["n1.md"], phase: "departed" });
  });

  test("Download saves the tab's text as it is when clicked as a file named for it", async () => {
    const b = await boot();
    const blobs: Blob[] = [];
    const names: string[] = [];
    // jsdom has no object URLs: the download's blob is read where the page
    // hands it to the browser.
    const urls = URL as unknown as Record<"createObjectURL" | "revokeObjectURL", unknown>;
    const had = { createObjectURL: urls.createObjectURL, revokeObjectURL: urls.revokeObjectURL };
    urls.createObjectURL = (blob: Blob) => (blobs.push(blob), "blob:recovery");
    urls.revokeObjectURL = () => {};
    onTestFinished(() => {
      Object.assign(urls, had);
    });
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (this: HTMLAnchorElement) {
      names.push(this.download);
    });
    await inert(b);
    b.p.harness.readTab("t1")!.content = "downloaded later";
    button(b, "Download")!.click();
    await settled(b);

    expect({ names, text: await blobs[0]?.text(), phase: b.cp.closeView.phase }).toEqual({
      names: ["n1.md"],
      text: "downloaded later",
      phase: "inert",
    });
  });
});

describe("the controller's status line", () => {
  test("shows why a close did not go, and dismisses", async () => {
    const b = await boot();
    host.answer("answer_window_close", () => "stale");
    await redDot(b);
    button(b, "Keep on this device and close")!.click();
    await settled(b);
    const shown = text(b, ".close-status .status-text");
    b.target.querySelector<HTMLButtonElement>(".close-status button")!.click();
    await settled(b);

    expect({ shown, after: b.target.querySelector(".close-status"), status: b.cp.closeView.status }).toEqual({
      shown: "Window changed; close it again to confirm.",
      after: null,
      status: null,
    });
  });
});
