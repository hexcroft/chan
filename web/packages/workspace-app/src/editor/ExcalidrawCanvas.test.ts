// @vitest-environment jsdom

import { flushSync, mount, tick, unmount, type ComponentProps } from "svelte";
// @ts-expect-error Svelte publishes no type for the reactive prop proxy used by its rune transform.
import { proxy } from "svelte/internal/client";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import ExcalidrawCanvas, { canonicalJson, distinctIds, noteVersions, sceneDeltas } from "./ExcalidrawCanvas.svelte";
import { boardPropsFromRender } from "../__tests__/excalidrawLibrary";
// Build-time contract: the offscreen shell is display: none (WKWebView leaks the island through visibility: hidden), and the island imports Excalidraw's stylesheet so it rides the island's chunk; vitest drops CSS.
import canvasSrc from "./ExcalidrawCanvas.svelte?raw";
import {
  acquireSceneSession,
  resetSceneSyncForTests,
  type SceneCanvasBinding,
  type SceneSession,
  type WireElement,
} from "../state/sceneSync.svelte";
import { setSocketFactory } from "../api/transport";
import { isLocalUnflushed, localEditsForTests, type FileTab } from "../state/tabs.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";

// Excalidraw + React are heavy; mock the three runtime modules the wrapper
// dynamic-imports so mounting the island in jsdom never pulls the real
// React runtime (mirrors diagram.test.ts). vi.mock is hoisted and
// intercepts dynamic imports too; the spies go through vi.hoisted so the
// hoisted mock factory can reference them without a TDZ error.
const { createRootMock, renderMock, unmountMock, modules, boardAppState } = vi.hoisted(() => {
  // The appState keys the library's serializer keeps, with the defaults a
  // board holds from its constructor and its restore gives a scene that
  // lacks them.
  const boardAppState: Record<string, unknown> = {
    gridSize: 20,
    gridStep: 5,
    gridModeEnabled: false,
    viewBackgroundColor: "#ffffff",
  };
  const renderMock = vi.fn();
  const unmountMock = vi.fn();
  const createRootMock = vi.fn(() => ({ render: renderMock, unmount: unmountMock }));
  const modules = {
    "react-dom/client": { createRoot: createRootMock },
    react: {
      Component: class {
        props: unknown;
        state: Record<string, unknown> = {};
        constructor(props: unknown) { this.props = props; }
      },
      createElement: (type: unknown, props: Record<string, unknown>, child?: unknown) =>
        ({ type, props: child === undefined ? props : { ...props, children: child } }),
    },
    "@excalidraw/excalidraw": {
      Excalidraw: () => null,
      // Mimics the real cleaner's shape: elements + the appState keys the
      // library exports, so the appState-baseline logic is testable.
      serializeAsJSON: (elements: unknown, appState: Record<string, unknown>) =>
        JSON.stringify({
          elements,
          appState: Object.fromEntries(
            Object.entries(appState).filter(([k]) => k in boardAppState),
          ),
          files: {},
        }),
      // Mimics the real restore's visible part: selection elements dropped, a
      // missing version made 1, and every appState key it knows answered, a
      // missing one at its default, the view keys the serializer drops among
      // them.
      restore: (
        data: {
          elements?: Record<string, unknown>[] | null;
          appState?: Record<string, unknown> | null;
          files?: Record<string, unknown> | null;
        } | null,
      ) => ({
        elements: (data?.elements ?? [])
          .filter((el) => el.type !== "selection")
          .map((el) => ({ ...el, version: el.version || 1 })),
        appState: Object.fromEntries(
          Object.entries({
            ...boardAppState,
            viewModeEnabled: false,
            zoom: { value: 1 },
            scrollX: 0,
            scrollY: 0,
            selectedElementIds: {},
            activeTool: { type: "selection" },
          }).map(([k, v]) => [k, data?.appState?.[k] ?? v]),
        ),
        files: data?.files ?? {},
      }),
      CaptureUpdateAction: { IMMEDIATELY: "IMMEDIATELY", EVENTUALLY: "EVENTUALLY", NEVER: "NEVER" },
      // Test double of the vendored LWW reconcile, id-keyed with the
      // version core of the real rule (the exact rule is pinned by the
      // server port and its tests); enough to observe which side survives.
      reconcileElements: (
        local: readonly Record<string, unknown>[],
        remote: readonly Record<string, unknown>[],
      ) => {
        const out = new Map<string, Record<string, unknown>>();
        for (const el of local) out.set(el.id as string, el);
        for (const el of remote) {
          const mine = out.get(el.id as string);
          if (!mine || (mine.version as number) <= (el.version as number)) {
            out.set(el.id as string, el);
          }
        }
        return [...out.values()];
      },
    },
  };
  return { createRootMock, renderMock, unmountMock, modules, boardAppState };
});
vi.mock("react-dom/client", () => modules["react-dom/client"]);
vi.mock("react", () => modules.react);
vi.mock("@excalidraw/excalidraw", () => modules["@excalidraw/excalidraw"]);

const mounted: Array<Record<string, unknown>> = [];
/// The exports of a mounted canvas the tests call.
type Canvas = { holdPendingEdits(): boolean; flushPendingEdits(): void };
const renderedBoard = () => boardPropsFromRender(renderMock.mock.calls.at(-1)![0]);

const resizeObservers = new Set<{ targets: Set<Element>; notify: () => void }>();
beforeEach(() => {
  vi.stubGlobal("ResizeObserver", class {
    targets = new Set<Element>();
    notify: () => void;
    constructor(callback: ResizeObserverCallback) {
      this.notify = () => callback([], this as unknown as ResizeObserver);
      resizeObservers.add(this);
    }
    observe(target: Element): void { this.targets.add(target); }
    disconnect(): void { resizeObservers.delete(this); }
  });
});

afterEach(() => {
  for (const c of mounted.splice(0)) unmount(c);
  document.body.innerHTML = "";
  createRootMock.mockClear();
  renderMock.mockClear();
  unmountMock.mockClear();
  resizeObservers.clear();
  vi.unstubAllGlobals();
});

describe("ExcalidrawCanvas island", () => {
  test("creates exactly one React root and renders the board", async () => {
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(
      mount(ExcalidrawCanvas, {
        target,
        props: { content: "", dark: false, onSceneChange: () => {} },
      }),
    );
    // onMount awaits the dynamic imports before it renders.
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    expect(createRootMock).toHaveBeenCalledTimes(1);
    expect(target.querySelector(".excalidraw-host")).not.toBeNull();
  });

  test("unmounting tears the React root down", async () => {
    const target = document.createElement("div");
    document.body.append(target);
    const comp = mount(ExcalidrawCanvas, {
      target,
      props: { content: "", dark: false, onSceneChange: () => {} },
    });
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    unmount(comp);
    expect(unmountMock).toHaveBeenCalledTimes(1);
  });
});

describe("the installed React error boundary", () => {
  test("unmounts the failing child before notifying the boundary once", async () => {
    const React = await vi.importActual<typeof import("react")>("react");
    const ReactDOM = await vi.importActual<typeof import("react-dom/client")>("react-dom/client");
    const { act } = await vi.importActual<{ act: (run: () => void) => Promise<void> }>("react-dom/test-utils");
    const events: string[] = [];
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    class Child extends React.Component<{ fail: boolean }> {
      componentWillUnmount(): void { events.push("unmount"); }
      render(): unknown {
        if (this.props.fail) throw new Error("render failed");
        return React.createElement("span", null, "drawing");
      }
    }
    class Boundary extends React.Component<{ children: unknown }, { failed: boolean }> {
      state = { failed: false };
      static getDerivedStateFromError(): { failed: boolean } { return { failed: true }; }
      componentDidCatch(): void { events.push("catch"); }
      render(): unknown { return this.state.failed ? null : this.props.children; }
    }
    const host = document.createElement("div");
    document.body.append(host);
    const root = ReactDOM.createRoot(host);
    try {
      await act(() => { root.render(React.createElement(Boundary, null, React.createElement(Child, { fail: false }))); });
      expect(host.textContent).toBe("drawing");
      await act(() => { root.render(React.createElement(Boundary, null, React.createElement(Child, { fail: true }))); });
      expect(events).toEqual(["unmount", "catch"]);
      expect(host.textContent).toBe("");
    } finally {
      await act(() => { root.unmount(); });
      errors.mockRestore();
      host.remove();
    }
  });
});

describe("inactive canvas tab hides via display:none (WKWebView island leak)", () => {
  // A GPU-composited Excalidraw island (the zoom/undo footer) leaks through
  // an ancestor's visibility:hidden in WKWebView; hiding the shell with
  // display:none stops it.
  test("the offscreen shell is display: none, not merely invisible", () => {
    expect(canvasSrc).toMatch(/\.excalidraw-shell\.offscreen \{\s*display: none;\s*\}/);
  });

  test("mounting with active:false applies the offscreen class", () => {
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(
      mount(ExcalidrawCanvas, {
        target,
        props: { content: "", dark: false, active: false, onSceneChange: () => {} },
      }),
    );
    const shell = target.querySelector(".excalidraw-shell");
    expect(shell).not.toBeNull();
    expect(shell?.classList.contains("offscreen")).toBe(true);
  });

  test("the active prop defaults true so a plain mount is not hidden", () => {
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(
      mount(ExcalidrawCanvas, {
        target,
        props: { content: "", dark: false, onSceneChange: () => {} },
      }),
    );
    const shell = target.querySelector(".excalidraw-shell");
    expect(shell?.classList.contains("offscreen")).toBe(false);
  });
});

describe("a theme switch", () => {
  // The board takes light or dark from its controlled `theme` prop, so a
  // switch is a re-render of the same root with the new prop. Mounted in
  // either theme and switched twice, the board's last render carries exactly
  // the props a fresh mount in that theme renders with, and the root is never
  // rebuilt, so the scene the library holds survives.
  const BOARD = JSON.stringify({ elements: [{ id: "r1", type: "rectangle", version: 1, isDeleted: false }] });

  /// The props the board was last rendered with, less its callbacks.
  const boardProps = () => JSON.parse(JSON.stringify(renderedBoard())) as Record<string, unknown>;

  async function freshProps(dark: boolean): Promise<Record<string, unknown>> {
    const target = document.createElement("div");
    document.body.append(target);
    const before = renderMock.mock.calls.length;
    const comp = mount(ExcalidrawCanvas, { target, props: { content: BOARD, dark, onSceneChange: () => {} } });
    await vi.waitFor(() => expect(renderMock.mock.calls.length).toBeGreaterThan(before));
    const props = boardProps();
    unmount(comp);
    target.remove();
    return props;
  }

  test.each([
    { mounted: "dark", order: [true, false, true] },
    { mounted: "light", order: [false, true, false] },
  ])("mounted $mounted and switched twice, each switch renders a fresh mount's props", async ({ order }) => {
    const reference = { dark: await freshProps(true), light: await freshProps(false) };
    expect(reference.dark.theme).toBe("dark");
    expect(reference.light.theme).toBe("light");

    const onSceneChange = vi.fn();
    const props = proxy({ content: BOARD, dark: order[0], onSceneChange });
    const target = document.createElement("div");
    document.body.append(target);
    const roots = createRootMock.mock.calls.length;
    const unmounts = unmountMock.mock.calls.length;
    mounted.push(mount(ExcalidrawCanvas, { target, props: props as ComponentProps<typeof ExcalidrawCanvas> }));
    await vi.waitFor(() => expect(createRootMock.mock.calls.length).toBe(roots + 1));
    await vi.waitFor(() => expect(boardProps()).toEqual(reference[order[0] ? "dark" : "light"]));

    for (const dark of order.slice(1)) {
      const renders = renderMock.mock.calls.length;
      props.dark = dark;
      flushSync();
      await tick();
      expect(renderMock.mock.calls.length, "the switch re-renders the board").toBeGreaterThan(renders);
      expect(boardProps(), `after the switch to ${dark ? "dark" : "light"}`).toEqual(reference[dark ? "dark" : "light"]);
    }
    expect(createRootMock.mock.calls.length, "one root for the board's life").toBe(roots + 1);
    expect(unmountMock.mock.calls.length, "the root was never torn down").toBe(unmounts);
    expect(onSceneChange, "a switch writes nothing to the buffer").not.toHaveBeenCalled();
  });
});

describe("a read-only canvas tab", () => {
  // The board is the one editor surface that ignored the tab's read-only
  // state, so read mode and a file with no user-write bit both left it
  // editable. Every change it produced was refused by the live session and
  // could never be confirmed, which is what leaves a save waiting for a
  // quiescence that cannot arrive.
  function renderProps(): Record<string, unknown> {
    return renderedBoard() as unknown as Record<string, unknown>;
  }

  test("renders the board in view mode", async () => {
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(
      mount(ExcalidrawCanvas, {
        target,
        props: { content: "", dark: false, readonly: true, onSceneChange: () => {} },
      }),
    );
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    expect(renderProps().viewModeEnabled).toBe(true);
  });

  test("a writable tab keeps its board editable", async () => {
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(
      mount(ExcalidrawCanvas, {
        target,
        props: { content: "", dark: false, onSceneChange: () => {} },
      }),
    );
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    expect(renderProps().viewModeEnabled).toBe(false);
  });
});

describe("excalidraw stays out of the eager bundle", () => {
  // FileEditorTab.test.ts covers the tab reaching this module only through a
  // dynamic import; this module in turn loads React and excalidraw on mount.
  test("importing the island loads no React or excalidraw; mounting it does", async () => {
    // A fresh module graph, with each runtime module counting its evaluations.
    vi.resetModules();
    const loaded: Record<string, number> = {};
    for (const [id, module] of Object.entries(modules)) {
      loaded[id] = 0;
      vi.doMock(id, () => {
        loaded[id]! += 1;
        return module;
      });
    }
    await import("./ExcalidrawCanvas.svelte");
    expect(loaded).toEqual({ "react-dom/client": 0, react: 0, "@excalidraw/excalidraw": 0 });

    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(
      mount(ExcalidrawCanvas, {
        target,
        props: { content: "", dark: false, onSceneChange: () => {} },
      }),
    );
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    expect(loaded).toEqual({ "react-dom/client": 1, react: 1, "@excalidraw/excalidraw": 1 });
  });

  test("the stylesheet is imported by the island, so it rides the island's chunk", () => {
    expect(canvasSrc).toMatch(/import "@excalidraw\/excalidraw\/index\.css"/);
  });
});

// ---- live scene session binding ---------------------------------------------

function wireEl(id: string, version: number, extra: Record<string, unknown> = {}): WireElement {
  return { id, type: "rectangle", version, versionNonce: 1, isDeleted: false, ...extra };
}

type FakeApi = {
  getSceneElementsIncludingDeleted: () => Record<string, unknown>[];
  getSceneElements: () => Record<string, unknown>[];
  getAppState: () => Record<string, unknown>;
  getFiles: () => Record<string, unknown>;
  addFiles: ReturnType<typeof vi.fn>;
  updateScene: ReturnType<typeof vi.fn>;
  refresh: ReturnType<typeof vi.fn>;
  setElements: (next: Record<string, unknown>[]) => void;
  setAppState: (patch: Record<string, unknown>) => void;
  setFiles: (next: Record<string, unknown>) => void;
  /// How long after an `updateScene` the library's render shows its appState;
  /// a timer due sooner runs first.
  renderAfter: number;
};

/// A board whose `updateScene` replaces the elements at once and shows the
/// appState it is handed only at a later task, as the library's render does
/// for an update from outside it, reporting the change through `report` then.
function fakeApi(initial: WireElement[] = [], report: () => void = () => {}): FakeApi {
  let elements: Record<string, unknown>[] = [...initial];
  let appState: Record<string, unknown> = { selectedElementIds: {}, ...boardAppState };
  let files: Record<string, unknown> = {};
  const updateScene = vi.fn((s: Record<string, unknown>) => {
    if (Array.isArray(s.elements)) elements = s.elements as Record<string, unknown>[];
    const next = s.appState && typeof s.appState === "object" ? (s.appState as Record<string, unknown>) : null;
    setTimeout(() => {
      if (next) appState = { ...appState, ...next };
      report();
    }, fake.renderAfter);
  });
  const fake: FakeApi = {
    renderAfter: 0,
    getSceneElementsIncludingDeleted: () => elements,
    getSceneElements: () => elements.filter((e) => e.isDeleted !== true),
    getAppState: () => appState,
    getFiles: () => files,
    addFiles: vi.fn(),
    updateScene,
    refresh: vi.fn(),
    setElements(next) {
      elements = next;
    },
    setAppState(patch) {
      appState = { ...appState, ...patch };
    },
    setFiles(next) {
      files = next;
    },
  };
  return fake;
}

type SessionStub = {
  bindCanvas: ReturnType<typeof vi.fn>;
  unbindCanvas: ReturnType<typeof vi.fn>;
  pushScene: ReturnType<typeof vi.fn>;
  /// Whether the session keeps a key the board offers as a claim, which the
  /// canvas asks at an adopt. These stubs stand for a session on a writable
  /// tab that still retries, which does.
  keepsAppStateClaim: () => boolean;
  sendCursor: ReturnType<typeof vi.fn>;
  bufferMirrored: ReturnType<typeof vi.fn>;
  noteHeldOffer: ReturnType<typeof vi.fn>;
  peerCursorSnapshot: () => Map<number, { w: string; x: number; y: number }>;
};

/// Mount the island with a stubbed session over a buffer that holds
/// `initial`, hand it a fake imperative API whose board holds the same, and
/// wait for the bind effect to hand the binding back.
async function mountBound(
  initial: WireElement[] = [],
  onSceneChange: (json: string) => void = () => {},
  props: Partial<ComponentProps<typeof ExcalidrawCanvas>> = {},
): Promise<{ api: FakeApi; session: SessionStub; binding: SceneCanvasBinding; canvas: Canvas }> {
  const target = document.createElement("div");
  document.body.append(target);
  let bound: SceneCanvasBinding | null = null;
  const session: SessionStub = {
    bindCanvas: vi.fn((b: SceneCanvasBinding) => {
      bound = b;
    }),
    unbindCanvas: vi.fn(),
    pushScene: vi.fn(() => true),
    keepsAppStateClaim: () => true,
    sendCursor: vi.fn(),
    bufferMirrored: vi.fn(),
    noteHeldOffer: vi.fn(),
    peerCursorSnapshot: () => new Map([[7, { w: "win-peer", x: 1.5, y: 2 }]]),
  };
  const canvas = mount(ExcalidrawCanvas, {
    target,
    props: {
      content: JSON.stringify({ elements: initial }),
      dark: false,
      onSceneChange,
      session: session as unknown as SceneSession,
      ...props,
    },
  });
  mounted.push(canvas);
  await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
  const rendered = renderedBoard();
  const api = fakeApi(initial, () => rendered.onChange());
  rendered.excalidrawAPI(api);
  await vi.waitFor(() => expect(session.bindCanvas).toHaveBeenCalled());
  return { api, session, binding: bound!, canvas };
}

/// The appStates the canvas handed the session to push.
const pushedAppStates = (session: SessionStub) =>
  session.pushScene.mock.calls.map((call) => call[1]).filter((appState) => appState !== undefined);

/// The library reports a change, as it does after each render.
function libraryChange(): void {
  renderedBoard().onChange();
}

describe("the canvas position after surrounding layout changes", () => {
  async function positionedBoard() {
    const frames = new Map<number, FrameRequestCallback>();
    let nextFrame = 0;
    vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
      frames.set(++nextFrame, callback);
      return nextFrame;
    });
    vi.stubGlobal("cancelAnimationFrame", (id: number) => frames.delete(id));
    const changed = vi.fn();
    const board = await mountBound([wireEl("kept", 1)], changed);
    board.binding.applySnapshot([wireEl("kept", 1)], {}, {});
    const host = document.querySelector<HTMLDivElement>(".excalidraw-host")!;
    let box = new DOMRect(40, 33, 900, 600);
    host.getBoundingClientRect = () => box;
    board.api.setAppState({ offsetLeft: 40, offsetTop: 33, zoom: { value: 1.5 }, scrollX: 10, scrollY: -20, selectedElementIds: { kept: true } });
    board.api.refresh.mockImplementation(() => {
      board.api.setAppState({ offsetLeft: box.left, offsetTop: box.top });
      libraryChange();
    });
    const paint = async () => {
      await tick();
      await Promise.resolve();
      const ready = [...frames.values()];
      frames.clear();
      for (const frame of ready) frame(performance.now());
    };
    await paint();
    board.api.refresh.mockClear();
    return { ...board, changed, host, frames, paint, move: (left: number, top = 33, width = 900) => { box = new DOMRect(left, top, width, 600); } };
  }

  test("a containing block resize refreshes a same-size board without editing the scene", async () => {
    const b = await positionedBoard();
    const view = structuredClone(b.api.getAppState());
    b.move(162);
    for (const observer of resizeObservers) {
      if (observer.targets.has(b.host.parentElement!)) {
        observer.notify();
        observer.notify();
      }
    }
    expect(b.frames.size).toBe(1);
    await b.paint();
    expect(b.api.refresh).toHaveBeenCalledTimes(1);
    expect(b.api.getAppState()).toEqual({ ...view, offsetLeft: 162 });
    // Flush the normal serializer, including the live-session path.
    (mounted.at(-1)!.flushPendingEdits as () => void)();
    expect(b.changed).not.toHaveBeenCalled();
    expect(b.session.pushScene).not.toHaveBeenCalled();
    for (const observer of resizeObservers) observer.notify();
    await b.paint();
    expect(b.api.refresh).toHaveBeenCalledTimes(1);
  });

  test.each(["style", "childList", "scroll", "animationend", "transitionend"])("an ancestor's %s can translate the canvas without a resize", async (kind) => {
    const b = await positionedBoard();
    b.move(162, 61);
    const ancestor = b.host.parentElement!.parentElement!;
    if (kind === "style") ancestor.style.marginLeft = "122px";
    else if (kind === "childList") ancestor.prepend(document.createElement("aside"));
    else ancestor.dispatchEvent(new Event(kind, { bubbles: kind !== "scroll" }));
    await b.paint();
    expect(b.api.refresh).toHaveBeenCalledTimes(1);
    expect(b.api.getAppState()).toMatchObject({ offsetLeft: 162, offsetTop: 61 });
  });

  test("a hidden board is measured only after it has visible geometry again", async () => {
    const b = await positionedBoard();
    b.move(162, 33, 0);
    b.host.parentElement!.classList.add("offscreen");
    await b.paint();
    expect(b.api.refresh).not.toHaveBeenCalled();
    b.move(162);
    b.host.parentElement!.classList.remove("offscreen");
    await b.paint();
    expect(b.api.refresh).toHaveBeenCalledTimes(1);
  });

  test("receiving the API schedules a measurement without another layout event", async () => {
    const b = await positionedBoard();
    b.move(162);
    renderedBoard().excalidrawAPI(b.api);
    await b.paint();
    expect(b.api.refresh).toHaveBeenCalledTimes(1);
  });

  test("teardown cancels queued work and removes the observers and listeners", async () => {
    const b = await positionedBoard();
    b.move(162);
    document.dispatchEvent(new Event("scroll"));
    expect(b.frames.size).toBe(1);
    const lateCallbacks = [...resizeObservers].map((observer) => observer.notify);
    await unmount(mounted.pop()!);
    expect(b.frames.size).toBe(0);
    expect(resizeObservers.size).toBe(0);
    document.body.style.marginTop = "10px";
    document.dispatchEvent(new Event("scroll"));
    document.body.dispatchEvent(new Event("animationend", { bubbles: true }));
    for (const callback of lateCallbacks) callback();
    expect(b.frames.size).toBe(0);
    await b.paint();
    expect(b.api.refresh).not.toHaveBeenCalled();
    expect(b.frames.size).toBe(0);
  });

  test("a late observer callback cannot schedule work after an idle board unmounts", async () => {
    const b = await positionedBoard();
    expect(b.frames.size).toBe(0);
    const lateCallbacks = [...resizeObservers].map((observer) => observer.notify);
    expect(lateCallbacks.length).toBeGreaterThan(0);
    await unmount(mounted.pop()!);
    expect(resizeObservers.size).toBe(0);
    for (const callback of lateCallbacks) callback();
    expect(b.frames.size).toBe(0);
    await b.paint();
    expect(b.api.refresh).not.toHaveBeenCalled();
  });
});

describe("a board that has not taken its first seed", () => {
  test("hands its session nothing", async () => {
    // The host gives a canvas a session only once its tab has loaded, so a
    // board mounted with a session and a load in flight is a pair of props
    // the host does not produce. It holds whatever the handover put there,
    // none of it the user's, and must not offer it.
    const target = document.createElement("div");
    document.body.append(target);
    const session: SessionStub = {
      bindCanvas: vi.fn(),
      unbindCanvas: vi.fn(),
      pushScene: vi.fn(() => true),
      keepsAppStateClaim: () => true,
      sendCursor: vi.fn(),
      bufferMirrored: vi.fn(),
      noteHeldOffer: vi.fn(),
      peerCursorSnapshot: () => new Map(),
    };
    mounted.push(
      mount(ExcalidrawCanvas, {
        target,
        props: {
          content: JSON.stringify({ elements: [wireEl("handed-over", 1)] }),
          dark: false,
          onSceneChange: () => {},
          session: session as unknown as SceneSession,
          loaded: false,
        },
      }),
    );
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    const rendered = renderedBoard();
    rendered.excalidrawAPI(fakeApi([wireEl("handed-over", 1)], () => rendered.onChange()));
    vi.useFakeTimers();
    rendered.onChange();
    vi.advanceTimersByTime(300);
    vi.useRealTimers();

    expect({ bound: session.bindCanvas.mock.calls.length, pushed: session.pushScene.mock.calls.length }).toEqual({
      bound: 0,
      pushed: 0,
    });
  });
});

describe("scene session binding loop safety", () => {
  test("a restored version matches an untouched board and a later edit still pushes", async () => {
    const withoutVersion = { id: "x", type: "rectangle", versionNonce: 1, isDeleted: false } as WireElement;
    const { api, session, binding } = await mountBound([withoutVersion]);
    expect(api.getSceneElementsIncludingDeleted()[0]!.version).toBe(1);

    binding.applySnapshot([wireEl("x", 1)], undefined, {});
    expect(binding.hasPendingLocal()).toBe(false);
    binding.flushPendingLocal();
    expect(session.pushScene).not.toHaveBeenCalled();

    api.setElements([wireEl("x", 2)]);
    expect(binding.hasPendingLocal()).toBe(true);
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledWith(
      [expect.objectContaining({ id: "x", version: 2 })],
      undefined,
      undefined,
    );
  });

  test("a remote apply never enters undo and never re-pushes", async () => {
    const { api, session, binding } = await mountBound([]);
    binding.applyUpdate({ elements: [wireEl("x", 5)] });

    const call = api.updateScene.mock.calls.find((c) =>
      ((c[0] as { elements?: { id: string }[] }).elements ?? []).some((el) => el.id === "x"),
    );
    expect(call).toBeDefined();
    expect((call![0] as Record<string, unknown>).captureUpdate).toBe("NEVER");

    expect(binding.hasPendingLocal()).toBe(false);
    binding.flushPendingLocal();
    expect(session.pushScene).not.toHaveBeenCalled();
  });

  test("a local change pushes once and the noted version never repeats", async () => {
    const { api, session, binding } = await mountBound([]);
    api.setElements([wireEl("a", 3)]);
    expect(binding.hasPendingLocal()).toBe(true);
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledTimes(1);
    expect(binding.hasPendingLocal()).toBe(false);
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledTimes(1);
  });

  test("a newer local element survives the reconcile and still pushes", async () => {
    const { api, session, binding } = await mountBound([wireEl("x", 7)]);
    binding.applyUpdate({ elements: [wireEl("x", 5)] });
    expect(api.getSceneElementsIncludingDeleted()[0]!.version).toBe(7);
    expect(binding.hasPendingLocal()).toBe(true);
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledWith(
      [expect.objectContaining({ id: "x", version: 7 })],
      undefined,
      undefined,
    );
  });

  test("collaborators repaint from the peer cursor snapshot", async () => {
    const { api, binding } = await mountBound([]);
    binding.collaboratorsChanged();
    const call = api.updateScene.mock.calls.find(
      (c) => (c[0] as Record<string, unknown>).collaborators !== undefined,
    );
    expect(call).toBeDefined();
    const collabs = (call![0] as { collaborators: Map<string, Record<string, unknown>> })
      .collaborators;
    const peer = collabs.get("7")!;
    // No roster row in this fixture: the window-id prefix identifies.
    expect(peer.username).toBe("win-peer");
    expect(peer.pointer).toEqual({ x: 1.5, y: 2, tool: "pointer" });
    expect((peer.color as { background: string }).background).toMatch(/^#/);
  });

  test("an adopted appState moves the baseline and never re-pushes", async () => {
    vi.useFakeTimers();
    const { api, session, binding } = await mountBound([]);
    const rendered = renderedBoard();

    // The authority fans an appState; adopting it must not echo back.
    binding.applyUpdate({ elements: [], appState: { ...boardAppState, gridSize: 5 } });
    rendered.onChange();
    vi.advanceTimersByTime(300);
    expect(session.pushScene).not.toHaveBeenCalled();

    // A genuine local appState change pushes exactly once.
    api.setAppState({ gridSize: 9 });
    rendered.onChange();
    vi.advanceTimersByTime(300);
    expect(session.pushScene).toHaveBeenCalledTimes(1);
    rendered.onChange();
    vi.advanceTimersByTime(300);
    expect(session.pushScene).toHaveBeenCalledTimes(1);
    vi.useRealTimers();
  });

  test("forgetting a push offers its files again", async () => {
    // `knownFiles` is the mark that keeps a file out of every later push,
    // so a push the authority never accepted has to drop it or the element
    // arrives referencing bytes nobody else has.
    const { api, session, binding } = await mountBound([]);
    const pasted = { "file-a": { dataURL: "data:image/png;base64,AAA" } };
    api.setFiles(pasted);
    api.setElements([wireEl("pasted", 2)]);

    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledTimes(1);
    expect(session.pushScene.mock.calls[0]![2]).toEqual(pasted);
    // Marked: nothing is offered a second time.
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledTimes(1);

    binding.forgetBroadcast([wireEl("pasted", 2)], pasted);
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledTimes(2);
    expect(session.pushScene.mock.calls[1]![2]).toEqual(pasted);
  });

  test("unmounting unbinds the session", async () => {
    const { session } = await mountBound([]);
    unmount(mounted.pop()!);
    expect(session.unbindCanvas).toHaveBeenCalledTimes(1);
  });

  test("a local delete pushes its tombstone", async () => {
    const { api, session, binding } = await mountBound([wireEl("a", 3)]);
    binding.flushPendingLocal();
    session.pushScene.mockClear();

    api.setElements([wireEl("a", 4, { isDeleted: true })]);
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledWith(
      [expect.objectContaining({ id: "a", version: 4, isDeleted: true })],
      undefined,
      undefined,
    );
  });

  test("a local delete beats a slower remote update of the same element", async () => {
    const { api, binding } = await mountBound([wireEl("x", 8, { isDeleted: true })]);
    binding.applyUpdate({ elements: [wireEl("x", 6)] });
    expect(api.getSceneElementsIncludingDeleted()).toEqual([
      expect.objectContaining({ id: "x", version: 8, isDeleted: true }),
    ]);
  });
});

describe("an untouched live board pushes no appState", () => {
  // The authority's frames carry an object's keys sorted, where the board
  // holds them in the library's order.
  const AUTHORITY_ORDER = { gridModeEnabled: false, gridSize: 20, gridStep: 5, viewBackgroundColor: "#ffffff" };

  test("a board that has adopted nothing offers the appState it seeded with to nobody", async () => {
    vi.useFakeTimers();
    try {
      // Bound to a session that replays nothing, as one between two sockets.
      const { session } = await mountBound([]);
      libraryChange();
      vi.advanceTimersByTime(300);

      expect(pushedAppStates(session)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  test("a stored appState of {} is not pushed back as the library's defaults", async () => {
    vi.useFakeTimers();
    try {
      const { session, binding } = await mountBound([]);
      binding.applySnapshot([], {}, {});
      binding.flushPendingLocal();
      libraryChange();
      vi.advanceTimersByTime(300);

      expect(pushedAppStates(session)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  test("a stored appState with keys the serializer drops is not pushed", async () => {
    vi.useFakeTimers();
    try {
      const { session, binding } = await mountBound([]);
      binding.applySnapshot([], { ...boardAppState, theme: "dark", zoom: { value: 2 } }, {});
      libraryChange();
      vi.advanceTimersByTime(300);

      expect(pushedAppStates(session)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  test("the serializer's keys in the authority's order are not pushed back", async () => {
    vi.useFakeTimers();
    try {
      const { session, binding } = await mountBound([]);
      binding.applySnapshot([], AUTHORITY_ORDER, {});
      libraryChange();
      vi.advanceTimersByTime(300);

      expect(pushedAppStates(session)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  test("an adopt hands the board only the appState keys the serializer keeps", async () => {
    const { api, binding } = await mountBound([]);
    api.updateScene.mockClear();
    binding.applySnapshot([], { ...boardAppState, theme: "dark", zoom: { value: 2 } }, {});

    const handed = api.updateScene.mock.calls
      .map((call) => (call[0] as { appState?: Record<string, unknown> }).appState)
      .filter((appState) => appState !== undefined);
    expect(handed.map((appState) => Object.keys(appState!).sort())).toEqual([Object.keys(boardAppState).sort()]);
  });

  test("a peer's change in the authority's order reaches the board and is not pushed back", async () => {
    vi.useFakeTimers();
    try {
      const { api, session, binding } = await mountBound([]);
      binding.applySnapshot([], { ...boardAppState }, {});
      libraryChange();
      vi.advanceTimersByTime(300);
      session.pushScene.mockClear();

      binding.applyUpdate({ elements: [], appState: { ...AUTHORITY_ORDER, viewBackgroundColor: "#000000" } });
      vi.advanceTimersByTime(300);

      expect({ shown: api.getAppState().viewBackgroundColor, pushed: pushedAppStates(session) }).toEqual({
        shown: "#000000",
        pushed: [],
      });
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("sceneDeltas bookkeeping", () => {
  test("delta detection keys on the recorded version", () => {
    const map = new Map<string, number>();
    const els = [wireEl("a", 1), wireEl("b", 2)];
    expect(sceneDeltas(els, map)).toHaveLength(2);
    noteVersions(map, els);
    expect(sceneDeltas(els, map)).toHaveLength(0);
    const bumped = [wireEl("a", 2), wireEl("b", 2)];
    expect(sceneDeltas(bumped, map).map((e) => e.id)).toEqual(["a"]);
  });
});

describe("a push between an adopt and the library's render of it", () => {
  // A peer's background, which the board shows only at the library's render.
  const PEER = { ...boardAppState, viewBackgroundColor: "#000000" };

  /// A bound board that has adopted the authority's appState and flushed it.
  async function settledBoard(onSceneChange: (json: string) => void = () => {}) {
    const bound = await mountBound([], onSceneChange);
    bound.binding.applySnapshot([], { ...boardAppState }, {});
    libraryChange();
    vi.advanceTimersByTime(300);
    bound.session.pushScene.mockClear();
    return bound;
  }

  test("a flush that comes due before the render pushes nothing older", async () => {
    vi.useFakeTimers();
    try {
      const onSceneChange = vi.fn();
      const { api, session, binding } = await settledBoard(onSceneChange);
      // A cursor frame's render arms the flush, and the library renders the
      // adopt after that timer has run.
      libraryChange();
      vi.advanceTimersByTime(150);
      api.renderAfter = 100;
      binding.applyUpdate({ elements: [], appState: PEER });
      vi.advanceTimersByTime(60);

      expect({
        shown: api.getAppState().viewBackgroundColor,
        pushed: pushedAppStates(session),
        mirrored: String(onSceneChange.mock.calls.at(-1)?.[0] ?? ""),
      }).toEqual({ shown: "#ffffff", pushed: [], mirrored: expect.stringContaining("#000000") });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a close's flush before the render pushes nothing older", async () => {
    vi.useFakeTimers();
    try {
      const onSceneChange = vi.fn();
      const { api, session, binding } = await settledBoard(onSceneChange);
      libraryChange();
      binding.applyUpdate({ elements: [], appState: PEER });
      (mounted.at(-1) as unknown as { flushPendingEdits: () => void }).flushPendingEdits();

      expect({
        shown: api.getAppState().viewBackgroundColor,
        pushed: pushedAppStates(session),
        mirrored: String(onSceneChange.mock.calls.at(-1)?.[0] ?? ""),
      }).toEqual({ shown: "#ffffff", pushed: [], mirrored: expect.stringContaining("#000000") });
    } finally {
      vi.useRealTimers();
    }
  });

  // The session pushes at once after a snapshot, after the bind's replay and
  // after an update while a save waits, with no render in between.
  test.each([
    ["a snapshot", (binding: SceneCanvasBinding) => binding.applySnapshot([], PEER, {})],
    ["an update", (binding: SceneCanvasBinding) => binding.applyUpdate({ elements: [], appState: PEER })],
  ])("a push right after %s is adopted sends nothing older", async (_frame, adopt) => {
    vi.useFakeTimers();
    try {
      const { session, binding } = await settledBoard();
      adopt(binding);
      binding.flushPendingLocal();

      expect(pushedAppStates(session)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("a live board's own appState change", () => {
  test.each([
    ["the grid", { gridModeEnabled: true }],
    ["the background", { viewBackgroundColor: "#123456" }],
  ])("a change of %s after an adopt pushes once", async (_what, change) => {
    vi.useFakeTimers();
    try {
      const { api, session, binding } = await mountBound([]);
      // The authority's frames sort an object's keys.
      binding.applySnapshot([], { gridModeEnabled: false, gridSize: 20, gridStep: 5, viewBackgroundColor: "#ffffff" }, {});
      libraryChange();
      vi.advanceTimersByTime(300);

      api.setAppState(change);
      libraryChange();
      vi.advanceTimersByTime(300);
      libraryChange();
      vi.advanceTimersByTime(300);

      // The keys this window changed, and none of the others.
      expect(pushedAppStates(session)).toEqual([change]);
    } finally {
      vi.useRealTimers();
    }
  });

  // The session asks for a flush of its own, as when a resolution's request
  // settles or a snapshot lands, with no question of what is pending first.
  test("a flush the session asks for inside the serialize wait offers a pick made in it, once", async () => {
    vi.useFakeTimers();
    try {
      const { api, session, binding } = await mountBound([]);
      binding.applySnapshot([], { gridModeEnabled: false, gridSize: 20, gridStep: 5, viewBackgroundColor: "#ffffff" }, {});
      libraryChange();
      vi.advanceTimersByTime(300);

      api.setAppState({ viewBackgroundColor: "#123456" });
      libraryChange();
      binding.flushPendingLocal();
      const flushed = pushedAppStates(session);
      vi.advanceTimersByTime(300);

      expect({ flushed, later: pushedAppStates(session) }).toEqual({
        flushed: [{ viewBackgroundColor: "#123456" }],
        later: [{ viewBackgroundColor: "#123456" }],
      });
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("the canvas's mirror and the session's saved mark", () => {
  test("an appState the session refuses is offered once, and its mirror is reported for the session to judge", async () => {
    vi.useFakeTimers();
    try {
      const onSceneChange = vi.fn();
      const { api, session, binding } = await mountBound([], onSceneChange);
      binding.applySnapshot([], { ...boardAppState }, {});
      libraryChange();
      vi.advanceTimersByTime(300);
      // The session drops the push: its socket is closing.
      session.pushScene.mockReturnValue(false);
      session.bufferMirrored.mockClear();

      session.pushScene.mockClear();

      api.setAppState({ gridModeEnabled: true });
      libraryChange();
      vi.advanceTimersByTime(300);
      // The session holds the refused appState as this window's claim, so a
      // later flush offers nothing of it.
      libraryChange();
      vi.advanceTimersByTime(300);
      binding.flushPendingLocal();

      expect({
        mirrored: String(onSceneChange.mock.calls.at(-1)?.[0] ?? ""),
        reported: session.bufferMirrored.mock.calls.length,
        offered: pushedAppStates(session),
      }).toEqual({
        mirrored: expect.stringContaining('"gridModeEnabled":true'),
        reported: 1,
        offered: [{ gridModeEnabled: true }],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a mirror of a peer's element is reported", async () => {
    vi.useFakeTimers();
    try {
      const { session, binding } = await mountBound([]);
      binding.applySnapshot([], { ...boardAppState }, {});
      libraryChange();
      vi.advanceTimersByTime(300);
      session.bufferMirrored.mockClear();

      binding.applyUpdate({ elements: [wireEl("peer", 1)] });
      vi.advanceTimersByTime(300);

      expect(session.bufferMirrored).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("canonicalJson", () => {
  test("the same keys and values in another order give one text, nested too", () => {
    const board = { gridSize: 20, gridStep: 5, grid: { mode: true, step: 5 }, viewBackgroundColor: "#ffffff" };
    const authority = { grid: { step: 5, mode: true }, gridSize: 20, gridStep: 5, viewBackgroundColor: "#ffffff" };
    expect(canonicalJson(board)).toBe(canonicalJson(authority));
    expect(canonicalJson(board)).not.toBe(canonicalJson({ ...authority, gridSize: 10 }));
  });
});

describe("a dropped push is not recorded as sent", () => {
  test("an element drawn while the channel is down survives to the reconnect", async () => {
    const { api, session, binding } = await mountBound([]);
    // The session drops the push: a closed socket, a missing snapshot, or a
    // read-only attach. Nothing reached the authority.
    session.pushScene.mockReturnValue(false);

    api.setElements([wireEl("a", 3)]);
    expect(binding.hasPendingLocal()).toBe(true);
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledTimes(1);

    // The element is still only local, so the reconnect flush must re-send it.
    expect(binding.hasPendingLocal()).toBe(true);
    session.pushScene.mockReturnValue(true);
    binding.flushPendingLocal();
    expect(session.pushScene).toHaveBeenCalledTimes(2);
    expect(binding.hasPendingLocal()).toBe(false);
  });
});

// A board notes what its session's authority holds, and offers only what
// differs. A rename gives the tab a session at its new path, whose authority
// is built from the file the move brought, and the host keeps the board
// mounted: a note taken from the first session says nothing of what the second
// one's authority holds.
describe("what a board has noted as its session's is of that session alone", () => {
  /// A class instance, as a session is: reactive props hand back the object
  /// they were given, where a plain object comes back wrapped anew at each
  /// assignment.
  class StubSession implements SessionStub {
    bindCanvas = vi.fn();
    unbindCanvas = vi.fn();
    pushScene = vi.fn(() => true);
    keepsAppStateClaim = () => true;
    sendCursor = vi.fn();
    bufferMirrored = vi.fn();
    noteHeldOffer = vi.fn();
    peerCursorSnapshot = () => new Map<number, { w: string; x: number; y: number }>();
  }
  const stubSession = (): SessionStub => new StubSession();
  const boundTo = (session: SessionStub) => session.bindCanvas.mock.calls.at(-1)![0] as SceneCanvasBinding;
  const offered = (session: SessionStub) =>
    session.pushScene.mock.calls.map((call) => (call[0] as WireElement[]).map((el) => el.id));
  const PASTED = { "file-a": { dataURL: "data:image/png;base64,AAA" } };

  /// A board over e1 bound to `first`, whose authority holds e1. The board
  /// then draws e2 over a pasted file, and `first` takes both.
  async function drewForItsFirstSession(first: SessionStub) {
    const props = proxy({
      content: JSON.stringify({ elements: [wireEl("e1", 1)] }),
      dark: false,
      onSceneChange: () => {},
      session: first as unknown as SceneSession | null,
    });
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(mount(ExcalidrawCanvas, { target, props: props as ComponentProps<typeof ExcalidrawCanvas> }));
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    const rendered = renderedBoard();
    const api = fakeApi([wireEl("e1", 1)], () => rendered.onChange());
    rendered.excalidrawAPI(api);
    await vi.waitFor(() => expect(first.bindCanvas).toHaveBeenCalled());
    const binding = boundTo(first);
    binding.applySnapshot([wireEl("e1", 1)], undefined, {});
    api.setFiles(PASTED);
    api.setElements([wireEl("e1", 1), wireEl("e2", 1)]);
    binding.flushPendingLocal();
    // Taken, so noted: nothing is offered a second time.
    binding.flushPendingLocal();
    expect({ offered: offered(first), files: first.pushScene.mock.calls[0]![2] }).toEqual({ offered: [["e2"]], files: PASTED });
    const give = async (session: SessionStub | null) => {
      props.session = session as unknown as SceneSession | null;
      flushSync();
      await tick();
    };
    return { api, binding, give };
  }

  test("a stroke and a file the first session took are offered to the session that takes its place, whose authority lacks them", async () => {
    const first = stubSession();
    const next = stubSession();
    const board = await drewForItsFirstSession(first);
    await board.give(next);
    // The file the move brought was written before e2: the snapshot of the
    // session at the new path holds e1 alone.
    boundTo(next).applySnapshot([wireEl("e1", 1)], undefined, {});
    boundTo(next).flushPendingLocal();

    expect({ unbound: first.unbindCanvas.mock.calls.length, offered: offered(next), files: next.pushScene.mock.calls[0]?.[2] }).toEqual({
      unbound: 1, offered: [["e2"]], files: PASTED,
    });
  });

  test("what the next session's snapshot holds is noted as its own and offered to nobody", async () => {
    const first = stubSession();
    const next = stubSession();
    const board = await drewForItsFirstSession(first);
    await board.give(next);
    boundTo(next).applySnapshot([wireEl("e1", 1), wireEl("e2", 1)], undefined, PASTED);
    boundTo(next).flushPendingLocal();

    expect(offered(next)).toEqual([]);
  });

  // A guard: the prop goes through null and back to the same session at a
  // reload and at a remount inside the release linger, and that session's
  // authority still holds what it took.
  test("the same session bound again is offered nothing it took", async () => {
    const first = stubSession();
    const board = await drewForItsFirstSession(first);
    await board.give(null);
    await board.give(first);
    board.binding.flushPendingLocal();

    expect({ bound: first.bindCanvas.mock.calls.length, offered: offered(first) }).toEqual({ bound: 2, offered: [["e2"]] });
  });
});

describe("the buffer the classic PUT would carry", () => {
  test("flushes the last stroke before unmounting the React root", async () => {
    vi.useFakeTimers();
    try {
      const onSceneChange = vi.fn();
      const { api, session } = await mountBound([], onSceneChange);
      const rendered = renderedBoard();
      api.setElements([wireEl("last-stroke", 1)]);
      rendered.onChange();
      vi.advanceTimersByTime(50);
      expect(onSceneChange).not.toHaveBeenCalled();
      await unmount(mounted.pop()!);

      expect(onSceneChange).toHaveBeenCalledWith(expect.stringContaining("last-stroke"));
      expect(session.pushScene).toHaveBeenCalled();
      expect(onSceneChange.mock.invocationCallOrder[0]).toBeLessThan(unmountMock.mock.invocationCallOrder[0]!);
      vi.advanceTimersByTime(250);
      expect(onSceneChange).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  // Whether the element is lost turns on what reaches the server, and the
  // classic PUT writes `tab.content`. The serialize mirror runs whether or
  // not a session is bound and whether or not the push was taken, so the
  // element a dropped push never sent is still in the buffer.
  test("a dropped push still mirrors the element into the tab buffer", async () => {
    vi.useFakeTimers();
    const onSceneChange = vi.fn();
    const { api, session } = await mountBound([], onSceneChange);
    session.pushScene.mockReturnValue(false);
    const rendered = renderedBoard();

    api.setElements([wireEl("drawn-during-outage", 3)]);
    rendered.onChange();
    vi.advanceTimersByTime(300);

    expect(session.pushScene).toHaveBeenCalled();
    expect(onSceneChange).toHaveBeenCalled();
    expect(String(onSceneChange.mock.calls.at(-1)![0])).toContain(
      "drawn-during-outage",
    );
    vi.useRealTimers();
  });
});

describe("distinctIds", () => {
  const ids = (elements: readonly unknown[]) => distinctIds(elements).map((el) => (el as { id?: unknown } | null)?.id);

  test("each element after the first of a repeated id takes the id and its place among the repeats", () => {
    expect(distinctIds([{ id: "a", x: 0 }, { id: "b", x: 1 }, { id: "a", x: 2 }, { id: "a", x: 3 }])).toEqual([
      { id: "a", x: 0 },
      { id: "b", x: 1 },
      { id: "a-2", x: 2 },
      { id: "a-3", x: 3 },
    ]);
  });

  test("a derived id passes over every id the scene holds, before the repeat or after it", () => {
    expect(ids([{ id: "a-2" }, { id: "a" }, { id: "a" }, { id: "a" }, { id: "a-3" }])).toEqual([
      "a-2",
      "a",
      "a-4",
      "a-5",
      "a-3",
    ]);
  });

  test("an element whose id is not a string is left as it is and repeats nothing", () => {
    const scene = [{ id: 7 }, { id: 7 }, { x: 1 }, { x: 2 }, null, { id: "a" }, { id: "a" }];
    expect(distinctIds(scene)).toEqual([{ id: 7 }, { id: 7 }, { x: 1 }, { x: 2 }, null, { id: "a" }, { id: "a-2" }]);
  });
});

describe("what a board holds that a push would offer", () => {
  test("a file the authority is not known to hold is pending, as an element is, until a push takes it", async () => {
    const { api, binding } = await mountBound([]);
    binding.applySnapshot([], undefined, {});
    const before = binding.hasPendingLocal();
    api.setFiles({ "file-a": { id: "file-a", dataURL: "data:image/png;base64,AAA" } });
    const added = binding.hasPendingLocal();
    binding.flushPendingLocal();

    expect({ before, added, taken: binding.hasPendingLocal() }).toEqual({ before: false, added: true, taken: false });
  });

  test("an appState key the board kept over an adopt is pending until it is offered", async () => {
    vi.useFakeTimers();
    try {
      const { api, binding, session } = await mountBound([]);
      binding.applySnapshot([], { ...boardAppState }, {});
      vi.advanceTimersByTime(300);
      // Picked inside the serialize wait, so no offer carries it when a
      // peer's appState arrives.
      api.setAppState({ gridModeEnabled: true });
      binding.applyUpdate({ elements: [], appState: { ...boardAppState, viewBackgroundColor: "#fafafa" } });
      const kept = binding.hasPendingLocal();
      binding.flushPendingLocal();

      expect({ kept, offered: pushedAppStates(session), after: binding.hasPendingLocal() }).toEqual({
        kept: true,
        offered: [{ gridModeEnabled: true }],
        after: false,
      });
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("a hold of a bound board's pending change", () => {
  test("mirrors the change, sends nothing, and leaves the timer to send it once", async () => {
    const onSceneChange = vi.fn();
    const { api, session, canvas } = await mountBound([], onSceneChange);
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      canvas.holdPendingEdits();
      const atHold = {
        mirrored: String(onSceneChange.mock.calls.at(-1)?.[0] ?? "").includes('"id":"stroke"'),
        reported: session.bufferMirrored.mock.calls.length,
        pushed: session.pushScene.mock.calls.length,
      };
      vi.advanceTimersByTime(300);
      const sent = session.pushScene.mock.calls.map((call) => (call[0] as WireElement[]).map((el) => el.id));
      vi.advanceTimersByTime(1000);

      expect({ atHold, sent, later: session.pushScene.mock.calls.length, mirrors: onSceneChange.mock.calls.length }).toEqual({
        atHold: { mirrored: true, reported: 1, pushed: 0 },
        sent: [["stroke"]],
        later: 1,
        mirrors: 1,
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("counts exactly what the timer's push then offers, and none of what the authority holds", async () => {
    const { api, session, binding, canvas } = await mountBound([wireEl("kept", 1)]);
    vi.useFakeTimers();
    try {
      binding.applySnapshot([wireEl("kept", 1)], { ...boardAppState }, {});
      vi.advanceTimersByTime(300);
      api.setElements([wireEl("kept", 1), wireEl("drawn", 1)]);
      api.setAppState({ gridModeEnabled: true });
      api.setFiles({ "file-a": { id: "file-a", dataURL: "data:image/png;base64,AAA" } });
      libraryChange();
      canvas.holdPendingEdits();
      vi.advanceTimersByTime(300);

      expect({ counted: session.noteHeldOffer.mock.calls, pushed: session.pushScene.mock.calls }).toEqual({
        counted: [[[expect.objectContaining({ id: "drawn" })], { gridModeEnabled: true }, { "file-a": expect.anything() }]],
        pushed: [[[expect.objectContaining({ id: "drawn" })], { gridModeEnabled: true }, { "file-a": expect.anything() }]],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a second hold with nothing new mirrors, reports and counts nothing more", async () => {
    const onSceneChange = vi.fn();
    const { api, session, canvas } = await mountBound([], onSceneChange);
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      canvas.holdPendingEdits();
      canvas.holdPendingEdits();

      expect({
        mirrored: onSceneChange.mock.calls.length,
        reported: session.bufferMirrored.mock.calls.length,
        counted: session.noteHeldOffer.mock.calls.length,
      }).toEqual({ mirrored: 1, reported: 1, counted: 1 });
    } finally {
      vi.useRealTimers();
    }
  });

  test("with no serialize pending, leaves the buffer as it is", async () => {
    const onSceneChange = vi.fn();
    const { api, session, canvas } = await mountBound([], onSceneChange);
    // The seed's own change has armed a serialize; it finds nothing new.
    canvas.flushPendingEdits();
    api.setElements([wireEl("unreported", 1)]);
    canvas.holdPendingEdits();

    expect({ mirrored: onSceneChange.mock.calls.length, counted: session.noteHeldOffer.mock.calls.length }).toEqual({
      mirrored: 0,
      counted: 0,
    });
  });

  test("a count that throws leaves the stroke mirrored and the timer to send it, and the hold reports its capture failed until the stroke is counted", async () => {
    const onSceneChange = vi.fn();
    const { api, session, canvas } = await mountBound([], onSceneChange);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.useFakeTimers();
    try {
      session.noteHeldOffer.mockImplementation(() => {
        throw new Error("count failed");
      });
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      const held = canvas.holdPendingEdits();
      const mirrored = String(onSceneChange.mock.calls.at(-1)?.[0] ?? "").includes('"id":"stroke"');
      const heldAgain = canvas.holdPendingEdits();
      vi.advanceTimersByTime(300);
      const afterSend = canvas.holdPendingEdits();

      expect({
        held,
        heldAgain,
        afterSend,
        mirrored,
        warned: warn.mock.calls.length,
        sent: session.pushScene.mock.calls.map((call) => (call[0] as WireElement[]).map((el) => el.id)),
      }).toEqual({ held: true, heldAgain: true, afterSend: false, mirrored: true, warned: 2, sent: [["stroke"]] });
    } finally {
      vi.useRealTimers();
      warn.mockRestore();
    }
  });

  test("a hold after a count that threw counts the stroke again, and reports the capture once that count succeeds", async () => {
    const { api, session, canvas } = await mountBound([]);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.useFakeTimers();
    try {
      session.noteHeldOffer.mockImplementationOnce(() => {
        throw new Error("count failed");
      });
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      const failed = canvas.holdPendingEdits();
      const retried = canvas.holdPendingEdits();

      expect({
        failed,
        retried,
        counted: session.noteHeldOffer.mock.calls.map((call) => (call[0] as WireElement[]).map((el) => el.id)),
      }).toEqual({ failed: true, retried: false, counted: [["stroke"], ["stroke"]] });
    } finally {
      vi.useRealTimers();
      warn.mockRestore();
    }
  });

  test("a hold that captures its change reports no failure", async () => {
    const { api, canvas } = await mountBound([]);
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();

      expect(canvas.holdPendingEdits()).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  test("a send that throws after a hold leaves the stroke mirrored", async () => {
    const onSceneChange = vi.fn();
    const { api, session, canvas } = await mountBound([], onSceneChange);
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      canvas.holdPendingEdits();
      session.pushScene.mockImplementation(() => {
        throw new Error("send failed");
      });

      expect(() => canvas.flushPendingEdits()).toThrow("send failed");
      expect(String(onSceneChange.mock.calls.at(-1)?.[0] ?? "")).toContain('"id":"stroke"');
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("a board with no session counts the person's changes", () => {
  async function soloBoard() {
    const target = document.createElement("div");
    document.body.append(target);
    const onSceneChange = vi.fn();
    const onLocalEdit = vi.fn();
    const canvas = mount(ExcalidrawCanvas, {
      target,
      props: { content: JSON.stringify({ elements: [] }), dark: false, onSceneChange, onLocalEdit },
    });
    mounted.push(canvas);
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    const rendered = renderedBoard();
    const api = fakeApi([], () => rendered.onChange());
    rendered.excalidrawAPI(api);
    return { api, canvas: canvas as Canvas, onSceneChange, onLocalEdit };
  }

  test("a hold counts a change once, and the flush its timer runs counts nothing more", async () => {
    const { api, canvas, onSceneChange, onLocalEdit } = await soloBoard();
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      canvas.holdPendingEdits();
      const atHold = onLocalEdit.mock.calls.length;
      vi.advanceTimersByTime(300);

      expect({ atHold, after: onLocalEdit.mock.calls.length, mirrors: onSceneChange.mock.calls.length }).toEqual({
        atHold: 1,
        after: 1,
        mirrors: 1,
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a count that throws leaves the hold reporting its capture failed until a later hold counts the change", async () => {
    const { api, canvas, onLocalEdit } = await soloBoard();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.useFakeTimers();
    try {
      onLocalEdit.mockImplementationOnce(() => {
        throw new Error("count failed");
      });
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      const failed = canvas.holdPendingEdits();
      vi.advanceTimersByTime(300);
      const afterTimer = onLocalEdit.mock.calls.length;
      const retried = canvas.holdPendingEdits();

      expect({ failed, afterTimer, retried, counts: onLocalEdit.mock.calls.length }).toEqual({
        failed: true,
        afterTimer: 1,
        retried: false,
        counts: 2,
      });
    } finally {
      vi.useRealTimers();
      warn.mockRestore();
    }
  });

  test("a flush counts each change it publishes and nothing when the scene is unchanged", async () => {
    const { api, onLocalEdit } = await soloBoard();
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      vi.advanceTimersByTime(300);
      const drawn = onLocalEdit.mock.calls.length;
      libraryChange();
      vi.advanceTimersByTime(300);

      expect({ drawn, unchanged: onLocalEdit.mock.calls.length }).toEqual({ drawn: 1, unchanged: 1 });
    } finally {
      vi.useRealTimers();
    }
  });
});

// A board over a live scene session, with the server played over a fake
// socket and the tab held by the layout, as the host runs it.
describe("a hold of a live board's pending change", () => {
  class SceneSocket {
    readyState = 0;
    sent: string[] = [];
    onopen: (() => void) | null = null;
    onmessage: ((e: { data: string }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;
    constructor(readonly url: string) {
      sockets.push(this);
    }
    send(s: string): void {
      this.sent.push(s);
    }
    close(): void {
      this.readyState = 3;
    }
    open(): void {
      this.readyState = 1;
      this.onopen?.();
    }
    frame(f: Record<string, unknown>): void {
      this.onmessage?.({ data: JSON.stringify(f) });
    }
    /// The pushes sent, as the server reads them.
    pushes(): { type: string; elements: WireElement[]; appState?: Record<string, unknown>; files?: Record<string, unknown> }[] {
      return this.sent.map((s) => JSON.parse(s) as ReturnType<SceneSocket["pushes"]>[number]).filter((f) => f.type === "push");
    }
  }
  const sockets: SceneSocket[] = [];
  const PATH = "boards/held.excalidraw";
  const MTIME = "1751234567890123456";
  const FILE = { "file-a": { id: "file-a", dataURL: "data:image/png;base64,AAA" } };

  beforeEach(() => {
    localStorage.setItem("chan.scenesync", "1");
    sockets.length = 0;
    setSocketFactory((url) => new SceneSocket(url) as unknown as WebSocket);
  });

  afterEach(() => {
    for (const c of mounted.splice(0)) unmount(c);
    vi.useRealTimers();
    resetSceneSyncForTests();
    setSocketFactory(null);
    resetLayout();
    localStorage.clear();
  });

  /// The drawing tab, its session and socket, and a board bound to the
  /// session whose host writes each mirror into the tab and hands the tab's
  /// text back as the board's content at once, its effects run before the
  /// mirror returns. The socket has taken `elements` as its first snapshot,
  /// and the board has shown what that snapshot handed it.
  async function liveBoard(elements: WireElement[] = [], tabExtra: Partial<FileTab> = {}) {
    const buffer = JSON.stringify({ elements });
    resetLayout([
      fileTab({ id: "held", path: PATH, fileKind: "text", mode: "canvas", content: buffer, saved: buffer, savedMtimeNs: MTIME, ...tabExtra }),
    ]);
    const tab = readTab("held")!;
    const session = acquireSceneSession(tab)!;
    const sock = sockets.at(-1)!;
    const props = proxy({
      content: tab.content,
      dark: false,
      readonly: tabExtra.readMode === true,
      session,
      onSceneChange: (json: string) => {
        tab.content = json;
        props.content = json;
        flushSync();
      },
    });
    const target = document.createElement("div");
    document.body.append(target);
    const canvas = mount(ExcalidrawCanvas, { target, props: props as ComponentProps<typeof ExcalidrawCanvas> });
    mounted.push(canvas);
    await vi.waitFor(() => expect(renderMock).toHaveBeenCalled());
    const rendered = renderedBoard();
    const api = fakeApi(elements, () => rendered.onChange());
    rendered.excalidrawAPI(api);
    flushSync();
    vi.useFakeTimers();
    sock.open();
    sock.frame({
      type: "snapshot", path: PATH, version: 0, elements, appState: {}, files: {}, dirty: false, conflicted: false,
      mtime_ns: MTIME, cursors: [],
    });
    vi.advanceTimersByTime(500);
    flushSync();
    return { tab, session, sock, api, canvas: canvas as Canvas };
  }

  const peerUpdate = (elements: WireElement[]) => ({ type: "update", version: 1, elements });

  test("a pending stroke at a hold is in the tab's text, nothing goes on the wire, and the timer sends it once", async () => {
    const { tab, sock, api, canvas } = await liveBoard();
    const sentBefore = sock.sent.length;
    api.setElements([wireEl("stroke", 1)]);
    libraryChange();
    canvas.holdPendingEdits();
    const atHold = { text: tab.content.includes('"id":"stroke"'), frames: sock.sent.length - sentBefore, unsaved: tab.content !== tab.saved };
    vi.advanceTimersByTime(300);
    const sent = sock.pushes().map((push) => push.elements.map((el) => el.id));
    vi.advanceTimersByTime(1000);

    expect({ atHold, sent, later: sock.pushes().length }).toEqual({
      atHold: { text: true, frames: 0, unsaved: true },
      sent: [["stroke"]],
      later: 1,
    });
  });

  test("a background picked before a hold stays this window's change and is sent when the timer runs", async () => {
    const { tab, sock, api, canvas } = await liveBoard();
    api.setAppState({ viewBackgroundColor: "#123456" });
    libraryChange();
    canvas.holdPendingEdits();
    flushSync();
    vi.advanceTimersByTime(300);

    expect({ text: tab.content.includes("#123456"), sent: sock.pushes().map((push) => push.appState?.viewBackgroundColor) }).toEqual({
      text: true,
      sent: ["#123456"],
    });
  });

  test("a hold that mirrors only a peer's change reads saved and sends nothing", async () => {
    const { tab, sock, canvas } = await liveBoard();
    sock.frame(peerUpdate([wireEl("peer", 1)]));
    vi.advanceTimersByTime(0);
    canvas.holdPendingEdits();

    expect({
      text: tab.content.includes('"id":"peer"'),
      saved: tab.saved === tab.content,
      pushes: sock.pushes().length,
      localUnflushed: isLocalUnflushed(tab.id),
    }).toEqual({ text: true, saved: true, pushes: 0, localUnflushed: false });
  });

  test("a held appState pick keeps the tab unsaved and unflushed until its push is acked and written", async () => {
    const { tab, session, sock, api, canvas } = await liveBoard();
    api.setAppState({ gridModeEnabled: true });
    libraryChange();
    canvas.holdPendingEdits();
    const atHold = { saved: tab.saved === tab.content, unflushed: session.hasUnflushedState(), local: isLocalUnflushed(tab.id) };
    vi.advanceTimersByTime(300);
    sock.frame({ type: "push-ok", version: 1, changed: true });
    const acked = { saved: tab.saved === tab.content, local: isLocalUnflushed(tab.id) };
    sock.frame({ type: "flush", dirty: false, mtime_ns: "1751234567890123457" });

    expect({ atHold, acked, written: isLocalUnflushed(tab.id) }).toEqual({
      atHold: { saved: false, unflushed: true, local: true },
      acked: { saved: true, local: true },
      written: false,
    });
  });

  test("a file the authority lacks keeps a held mirror unsaved and the tab unflushed, and the timer sends the file", async () => {
    const { tab, session, sock, api, canvas } = await liveBoard();
    api.setFiles(FILE);
    sock.frame(peerUpdate([wireEl("peer", 1)]));
    vi.advanceTimersByTime(0);
    canvas.holdPendingEdits();
    const atHold = {
      text: tab.content.includes('"id":"peer"'),
      saved: tab.saved === tab.content,
      unflushed: session.hasUnflushedState(),
      local: isLocalUnflushed(tab.id),
      pushes: sock.pushes().length,
    };
    vi.advanceTimersByTime(300);

    expect({ atHold, sent: sock.pushes().map((push) => Object.keys(push.files ?? {})) }).toEqual({
      atHold: { text: true, saved: false, unflushed: true, local: true, pushes: 0 },
      sent: [["file-a"]],
    });
  });

  test("a file the authority lacks reads unflushed on a board with nothing else pending", async () => {
    const { session, api } = await liveBoard();
    const before = session.hasUnflushedState();
    api.setFiles(FILE);

    expect({ before, after: session.hasUnflushedState() }).toEqual({ before: false, after: true });
  });

  test("a file on a read-only board keeps the tab unconfirmed when a peer's change is mirrored", async () => {
    const { tab, sock, api } = await liveBoard([], { readMode: true });
    api.setFiles(FILE);
    sock.frame(peerUpdate([wireEl("peer", 1)]));
    vi.advanceTimersByTime(300);

    expect({ text: tab.content.includes('"id":"peer"'), saved: tab.saved === tab.content, pushes: sock.pushes().length }).toEqual({
      text: true,
      saved: false,
      pushes: 0,
    });
  });

  test("a stroke held and then sent by the timer is counted as one edit", async () => {
    const { tab, sock, api, canvas } = await liveBoard();
    const before = localEditsForTests(tab.id);
    api.setElements([wireEl("stroke", 1)]);
    libraryChange();
    canvas.holdPendingEdits();
    const atHold = localEditsForTests(tab.id) - before;
    vi.advanceTimersByTime(300);
    sock.frame({ type: "push-ok", version: 1, changed: true });

    expect({ atHold, sent: sock.pushes().length, counted: localEditsForTests(tab.id) - before }).toEqual({
      atHold: 1,
      sent: 1,
      counted: 1,
    });
  });

  test("a peer's newer version of an element, on the board at a hold, is not counted", async () => {
    const { tab, sock, canvas } = await liveBoard([wireEl("shared", 1)]);
    const before = localEditsForTests(tab.id);
    sock.frame(peerUpdate([wireEl("shared", 2)]));
    vi.advanceTimersByTime(0);
    canvas.holdPendingEdits();
    vi.advanceTimersByTime(300);

    expect({ text: tab.content.includes('"version":2'), counted: localEditsForTests(tab.id) - before, pushes: sock.pushes().length }).toEqual({
      text: true,
      counted: 0,
      pushes: 0,
    });
  });

  // A pick changes the appState alone, which the serializer takes at the
  // timer's flush: until that runs only the board holds it.
  test("a background picked inside the serialize wait reads as this window's unflushed change before the timer runs", async () => {
    const { tab, sock, api } = await liveBoard();
    api.setAppState({ viewBackgroundColor: "#123456" });
    libraryChange();
    const waiting = { local: isLocalUnflushed(tab.id), pushes: sock.pushes().length };
    vi.advanceTimersByTime(300);

    expect({ waiting, sent: sock.pushes().map((push) => push.appState?.viewBackgroundColor) }).toEqual({
      waiting: { local: true, pushes: 0 },
      sent: ["#123456"],
    });
  });

  test("a save's flush inside the serialize wait sends a background picked in it, and the timer sends it no second time", async () => {
    const { session, sock, api } = await liveBoard();
    api.setAppState({ viewBackgroundColor: "#123456" });
    libraryChange();
    void session.flush();
    const flushed = sock.pushes().map((push) => push.appState?.viewBackgroundColor);
    vi.advanceTimersByTime(300);

    expect({ flushed, later: sock.pushes().length }).toEqual({ flushed: ["#123456"], later: 1 });
  });
});

// While a close holds the board's tab frozen, the board is in view mode and
// puts nothing in the tab's buffer and offers nothing to its session: the
// close has captured the buffer it keeps or discards. What waited is
// published once the close lets the tab go.
describe("a board whose tab a close holds frozen", () => {
  /// Whether the close holds the tab frozen, read reactively as the barrier is.
  type Freeze = { on: boolean };
  const sent = (session: { pushScene: ReturnType<typeof vi.fn> }) =>
    session.pushScene.mock.calls.map((call) => (call[0] as WireElement[]).map((el) => el.id));
  const mirroredIds = (onSceneChange: ReturnType<typeof vi.fn>) =>
    onSceneChange.mock.calls.map((call) =>
      (JSON.parse(String(call[0])) as { elements: { id: string }[] }).elements.map((el) => el.id),
    );

  /// A bound board with the change its seed reported published, so no
  /// serialize waits when a test begins.
  async function frozenBoard() {
    const freeze: Freeze = proxy({ on: false });
    const onSceneChange = vi.fn();
    const bound = await mountBound([], onSceneChange, { frozen: () => freeze.on });
    await new Promise((resolve) => setTimeout(resolve, 0));
    bound.canvas.flushPendingEdits();
    return { ...bound, freeze, onSceneChange };
  }

  test("a change that arrives frozen gets the full publish delay after a quick thaw", async () => {
    const { api, session, freeze, onSceneChange } = await frozenBoard();
    vi.useFakeTimers();
    try {
      freeze.on = true;
      flushSync();
      api.setElements([wireEl("peer", 1)]);
      libraryChange();
      vi.advanceTimersByTime(120);
      freeze.on = false;
      flushSync();
      vi.advanceTimersByTime(199);
      const early = { mirrored: mirroredIds(onSceneChange), sent: sent(session) };
      vi.advanceTimersByTime(1);

      expect({ early, mirrored: mirroredIds(onSceneChange), sent: sent(session) }).toEqual({
        early: { mirrored: [], sent: [] },
        mirrored: [["peer"]],
        sent: [["peer"]],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("renders in view mode while frozen, and editable again once let go", async () => {
    const { freeze } = await frozenBoard();
    const before = renderedBoard().viewModeEnabled;
    freeze.on = true;
    flushSync();
    const frozen = renderedBoard().viewModeEnabled;
    freeze.on = false;
    flushSync();

    expect({ before, frozen, after: renderedBoard().viewModeEnabled }).toEqual({ before: false, frozen: true, after: false });
  });

  test("a last stroke made before the freeze is in the tab's buffer from the close's hold, and nothing is sent while frozen", async () => {
    const { api, session, canvas, freeze, onSceneChange } = await frozenBoard();
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("last", 1)]);
      libraryChange();
      const held = canvas.holdPendingEdits();
      freeze.on = true;
      flushSync();
      vi.advanceTimersByTime(300);

      expect({ held, mirrored: mirroredIds(onSceneChange), sent: sent(session) }).toEqual({
        held: false,
        mirrored: [["last"]],
        sent: [],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a serialize armed before the freeze does nothing when it comes due frozen, and runs once the tab is let go", async () => {
    const { api, session, freeze, onSceneChange } = await frozenBoard();
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      freeze.on = true;
      flushSync();
      vi.advanceTimersByTime(1000);
      const frozen = { mirrored: mirroredIds(onSceneChange), sent: sent(session) };
      freeze.on = false;
      flushSync();
      vi.advanceTimersByTime(300);

      expect({ frozen, mirrored: mirroredIds(onSceneChange), sent: sent(session) }).toEqual({
        frozen: { mirrored: [], sent: [] },
        mirrored: [["stroke"]],
        sent: [["stroke"]],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a flush asked while frozen, as a send before a close or a teardown asks, mirrors and sends nothing", async () => {
    const { api, session, canvas, freeze, onSceneChange } = await frozenBoard();
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      freeze.on = true;
      flushSync();
      canvas.flushPendingEdits();

      expect({ mirrored: mirroredIds(onSceneChange), sent: sent(session) }).toEqual({ mirrored: [], sent: [] });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a hold asked while frozen puts nothing in the tab's buffer, and the stroke it found is published once the tab is let go", async () => {
    const { api, session, canvas, freeze, onSceneChange } = await frozenBoard();
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      freeze.on = true;
      flushSync();
      const held = canvas.holdPendingEdits();
      const frozen = { held, mirrored: mirroredIds(onSceneChange), sent: sent(session) };
      vi.advanceTimersByTime(1000);
      freeze.on = false;
      flushSync();
      vi.advanceTimersByTime(300);

      expect({ frozen, mirrored: mirroredIds(onSceneChange), sent: sent(session) }).toEqual({
        frozen: { held: false, mirrored: [], sent: [] },
        mirrored: [["stroke"]],
        sent: [["stroke"]],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a change the library reports while frozen arms nothing a hold would mirror, and is published once the tab is let go", async () => {
    const { api, session, canvas, freeze, onSceneChange } = await frozenBoard();
    vi.useFakeTimers();
    try {
      freeze.on = true;
      flushSync();
      api.setElements([wireEl("peer", 1)]);
      libraryChange();
      const held = canvas.holdPendingEdits();
      vi.advanceTimersByTime(1000);
      const frozen = { held, mirrored: mirroredIds(onSceneChange), sent: sent(session) };
      freeze.on = false;
      flushSync();
      vi.advanceTimersByTime(300);

      expect({ frozen, mirrored: mirroredIds(onSceneChange), sent: sent(session) }).toEqual({
        frozen: { held: false, mirrored: [], sent: [] },
        mirrored: [["peer"]],
        sent: [["peer"]],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  // The serialize a release arms is the board's own normal publish, so it
  // reads the freeze when it comes due like any other: let go, it publishes
  // what waited; frozen again by the next close, it waits for that close.
  test("the serialize a close's release arms waits again when the next close freezes the tab before it comes due", async () => {
    const { api, session, freeze, onSceneChange } = await frozenBoard();
    vi.useFakeTimers();
    try {
      api.setElements([wireEl("stroke", 1)]);
      libraryChange();
      freeze.on = true;
      flushSync();
      vi.advanceTimersByTime(300);
      freeze.on = false;
      flushSync();
      freeze.on = true;
      flushSync();
      vi.advanceTimersByTime(1000);
      const underNext = { mirrored: mirroredIds(onSceneChange), sent: sent(session) };
      freeze.on = false;
      flushSync();
      vi.advanceTimersByTime(300);

      expect({ underNext, mirrored: mirroredIds(onSceneChange), sent: sent(session) }).toEqual({
        underNext: { mirrored: [], sent: [] },
        mirrored: [["stroke"]],
        sent: [["stroke"]],
      });
    } finally {
      vi.useRealTimers();
    }
  });
});
