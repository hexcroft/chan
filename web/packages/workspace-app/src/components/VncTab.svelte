<script lang="ts">
  // Native VNC client tab backed by `@novnc/novnc` over chan-server's binary
  // WebSocket bridge (`/api/vnc/ws`).
  //
  // Keyboard handling stays ungrabbed: chan shortcuts marked `escapeTerminal`
  // and macOS desktop menubar chords intercept at the host capture phase so
  // they never leak to the remote desktop, while the VNC key bar below the
  // viewport sends Esc, Tab, sticky modifiers (Ctrl/Alt/Super/Shift),
  // Ctrl+Alt+Del, F1-F12, Paste, and arrows on desktop, web, and mobile.
  import { onDestroy, onMount, tick, untrack } from "svelte";
  import { privateText } from "@chan/web-shared/privacy";
  import Check from "@lucide/svelte/icons/check";
  import ClipboardPaste from "@lucide/svelte/icons/clipboard-paste";
  import CommandIcon from "@lucide/svelte/icons/command";
  import Eye from "@lucide/svelte/icons/eye";
  import KeyRound from "@lucide/svelte/icons/key-round";
  import Keyboard from "@lucide/svelte/icons/keyboard";
  import Monitor from "@lucide/svelte/icons/monitor";
  import RefreshCw from "@lucide/svelte/icons/refresh-cw";
  import Settings2 from "@lucide/svelte/icons/settings-2";
  import X from "@lucide/svelte/icons/x";
  import { sessionWindowId } from "../api/client";
  import { clientDetached, onClientDetached } from "../api/clientSession";
  import { isTauriDesktop, readClipboardText, writeClipboardText } from "../api/desktop";
  import { createSocket } from "../api/transport";
  import { commandTitle } from "../state/commands";
  import "../state/commands/install";
  import { mayFocus } from "../state/keyboardOwner.svelte";
  import { isMenubarWindowChord } from "../state/menubarChords";
  import { chordFor, currentOS, shortcutLabel, shouldEscapeTerminal } from "../state/shortcuts";
  import {
    appInputBlocked,
    modalDialogOpen,
    openCommandLauncherFromMenu,
    setTransientStatus,
  } from "../state/store.svelte";
  import { closeTabMenu, tabMenu } from "../state/tabMenu.svelte";
  import {
    closeTab,
    flipHybrid,
    panesHaveSides,
    tabFocusPulse,
    type PaneSide,
    type VncTab as VncTabState,
  } from "../state/tabs.svelte";
  import {
    registerVncController,
    setVncConnectionState,
    setVncScaleMode,
    toggleVncKeyBar,
    toggleVncViewOnly,
    type VncConnectionState,
  } from "../state/vnc.svelte";
  import {
    cycleLatchMode,
    isMobileTouchHost,
    type LatchMode,
  } from "../terminal/mobileKeyboard";
  import {
    isModifierKeyCode,
    VNC_BAR_KEYS,
    VNC_MODIFIER_BY_ID,
    VNC_MODIFIERS,
    vncKeysymForChar,
    vncUsKey,
    XK_BackSpace,
    XK_Escape,
    XK_Return,
    XK_Shift_L,
    XK_Tab,
    type VncBarKeyId,
    type VncModifierId,
  } from "../vnc/keys";
  import { loadVncRfb, type VncRfbInstance } from "../vnc/loader";
  import { vncTargetLabel, vncWsUrl } from "../vnc/target";
  import HamburgerMenu from "./HamburgerMenu.svelte";
  import VncKeyBar from "./VncKeyBar.svelte";

  let {
    tab,
    paneId,
    side = "a",
    active,
    focused,
  }: {
    tab: VncTabState;
    paneId: string;
    side?: PaneSide;
    active: boolean;
    focused: boolean;
  } = $props();

  let hostEl: HTMLDivElement | undefined = $state();
  let mobileInputEl: HTMLTextAreaElement | undefined = $state();
  let credInputEl: HTMLInputElement | undefined = $state();
  let menu: HamburgerMenu | undefined = $state();
  let menuOpen = $state(false);

  let status = $state<VncConnectionState>("connecting");
  let disconnectReason = $state<string | null>(null);
  let desktopName = $state<string | null>(null);
  let credentialTypes = $state<string[]>([]);
  let credUsername = $state("");
  let credPassword = $state("");
  let credTarget = $state("");
  let fnOpen = $state(false);
  let touchHost = $state(isMobileTouchHost());
  let softKeyboardOpen = $state(false);

  let modifiers = $state<Record<VncModifierId, LatchMode>>({
    ctrl: "off",
    alt: "off",
    super: "off",
    shift: "off",
  });

  const MAX_CLIPBOARD_BYTES = 1024 * 1024;

  // Tracks the exact modifiers for which a key-down has been sent on the live
  // RFB instance so every down is paired with an up on release, blur, or close.
  const heldModifiers = new Set<VncModifierId>();

  let rfb: VncRfbInstance | null = null;
  let activeSocket: WebSocket | null = null;
  let closeFallback: number | undefined;
  let connectAttempt = 0;
  let destroyed = false;
  let lastFocusPulse = -1;

  const displayTarget = $derived(privateText(vncTargetLabel(tab.target), "VNC"));
  const showKeyBar = $derived(tab.keyBarOpen || (touchHost && softKeyboardOpen));
  const launcherLabel = shortcutLabel("app.launcher.toggle");
  const menuHeight = $derived(42 + 34 * (9 + (panesHaveSides() ? 1 : 0)));

  function chordLabel(id: string): string {
    return chordFor(id) ?? "";
  }

  function clearCredentials(): void {
    credUsername = "";
    credPassword = "";
    credTarget = "";
    credentialTypes = [];
  }

  function releaseAllModifiers(sendUp: boolean): void {
    for (const spec of VNC_MODIFIERS) {
      modifiers[spec.id] = "off";
      if (heldModifiers.has(spec.id)) {
        heldModifiers.delete(spec.id);
        if (sendUp && status === "connected" && rfb && !rfb.viewOnly) {
          rfb.sendKey(spec.keysym, spec.code, false);
        }
      }
    }
  }

  function consumeOneshotModifiers(): void {
    for (const spec of VNC_MODIFIERS) {
      if (modifiers[spec.id] !== "oneshot") continue;
      modifiers[spec.id] = "off";
      if (heldModifiers.has(spec.id)) {
        heldModifiers.delete(spec.id);
        if (status === "connected" && rfb && !tab.viewOnly) {
          rfb.sendKey(spec.keysym, spec.code, false);
        }
      }
    }
  }

  function toggleModifier(id: VncModifierId): void {
    if (tab.viewOnly || status !== "connected" || !rfb) return;
    const spec = VNC_MODIFIER_BY_ID[id];
    const next = cycleLatchMode(modifiers[id]);
    modifiers[id] = next;
    if (next !== "off" && !heldModifiers.has(id)) {
      heldModifiers.add(id);
      rfb.sendKey(spec.keysym, spec.code, true);
    } else if (next === "off" && heldModifiers.has(id)) {
      heldModifiers.delete(id);
      rfb.sendKey(spec.keysym, spec.code, false);
    }
    focusInputSurface();
  }

  function sendKeyPress(keysym: number, code: string | null): void {
    if (tab.viewOnly || status !== "connected" || !rfb) return;
    rfb.sendKey(keysym, code, true);
    rfb.sendKey(keysym, code, false);
    consumeOneshotModifiers();
  }

  function handleBarKey(keyId: VncBarKeyId): void {
    const spec = VNC_BAR_KEYS[keyId];
    sendKeyPress(spec.keysym, spec.code);
    focusInputSurface();
  }

  function sendCtrlAltDel(): void {
    if (tab.viewOnly || status !== "connected" || !rfb) return;
    releaseAllModifiers(true);
    rfb.sendCtrlAltDel();
    focusInputSurface();
  }

  async function pasteClipboard(): Promise<void> {
    if (tab.viewOnly || status !== "connected" || !rfb) return;
    let text = "";
    try {
      text = (await readClipboardText()) ?? "";
    } catch {
      text = "";
    }
    if (!text) return;
    rfb.clipboardPasteFrom(text);
    setTransientStatus("Sent clipboard to VNC");
    focusInputSurface();
  }

  function focusInputSurface(): void {
    if (!active || !focused || appInputBlocked() || modalDialogOpen()) return;
    if (touchHost && softKeyboardOpen && mobileInputEl && mayFocus(mobileInputEl)) {
      mobileInputEl.focus({ preventScroll: true });
      return;
    }
    if (status === "connected" && rfb && hostEl && mayFocus(hostEl)) {
      rfb.focus({ preventScroll: true });
    }
  }

  function toggleSoftKeyboard(): void {
    if (tab.viewOnly || !mobileInputEl) return;
    if (softKeyboardOpen) {
      mobileInputEl.blur();
      softKeyboardOpen = false;
    } else {
      mobileInputEl.focus({ preventScroll: true });
      softKeyboardOpen = true;
    }
  }

  function onMobileInput(e: Event): void {
    const el = e.currentTarget as HTMLTextAreaElement;
    const text = el.value;
    el.value = "";
    if (!text || tab.viewOnly || status !== "connected" || !rfb) return;
    for (const ch of text) {
      const keysym = vncKeysymForChar(ch);
      if (keysym === null) continue;
      // QEMU needs physical Shift for capitals and punctuation. Leave a
      // latched Shift to the key bar and keep the keysym for X11 servers.
      const key = vncUsKey(ch);
      if (key?.shift && modifiers.shift === "off") {
        rfb.sendKey(XK_Shift_L, "ShiftLeft", true);
        try {
          sendKeyPress(keysym, key.code);
        } finally {
          rfb.sendKey(XK_Shift_L, "ShiftLeft", false);
        }
      } else {
        sendKeyPress(keysym, key?.code ?? null);
      }
    }
  }

  function onMobileKeydown(e: KeyboardEvent): void {
    if (e.isComposing || tab.viewOnly || status !== "connected" || !rfb) return;
    if (e.key === "Backspace") {
      e.preventDefault();
      sendKeyPress(XK_BackSpace, "Backspace");
    } else if (e.key === "Enter") {
      e.preventDefault();
      sendKeyPress(XK_Return, "Enter");
    } else if (e.key === "Tab") {
      e.preventDefault();
      sendKeyPress(XK_Tab, "Tab");
    } else if (e.key === "Escape") {
      e.preventDefault();
      sendKeyPress(XK_Escape, "Escape");
    }
  }

  // Capture-phase host listener keeps chan shortcuts and macOS menubar chords
  // working without leaking them to noVNC's canvas handler.
  function onHostKeydownCapture(e: KeyboardEvent): void {
    if (e.isComposing) return;
    if (appInputBlocked() || modalDialogOpen()) {
      e.stopPropagation();
      e.preventDefault();
      return;
    }
    if (isMenubarWindowChord(e, isTauriDesktop() && currentOS() === "mac")) {
      // Stop before noVNC's canvas handler while leaving default intact so
      // WKWebView hands the chord to the macOS menubar.
      e.stopPropagation();
      return;
    }
    if (shouldEscapeTerminal(e)) {
      e.stopPropagation();
      const cloned = new KeyboardEvent("keydown", {
        key: e.key,
        code: e.code,
        ctrlKey: e.ctrlKey,
        altKey: e.altKey,
        metaKey: e.metaKey,
        shiftKey: e.shiftKey,
        repeat: e.repeat,
        isComposing: e.isComposing,
        modifierAltGraph: e.getModifierState?.("AltGraph") ?? false,
        bubbles: true,
        cancelable: true,
      });
      if (!document.dispatchEvent(cloned)) {
        e.preventDefault();
      }
    }
  }

  function onHostKeyupCapture(e: KeyboardEvent): void {
    if (e.isComposing || isModifierKeyCode(e.code)) return;
    if (
      modifiers.ctrl === "oneshot" ||
      modifiers.alt === "oneshot" ||
      modifiers.super === "oneshot" ||
      modifiers.shift === "oneshot"
    ) {
      queueMicrotask(() => consumeOneshotModifiers());
    }
  }

  function teardownConnection(reason: string | null = null): void {
    connectAttempt += 1;
    window.clearTimeout(closeFallback);
    closeFallback = undefined;
    releaseAllModifiers(true);
    clearCredentials();
    const currentRfb = rfb;
    const currentSocket = activeSocket;
    rfb = null;
    activeSocket = null;
    if (currentRfb) {
      try {
        currentRfb.disconnect();
      } catch {
        // Already disconnected.
      }
    } else if (currentSocket) {
      try {
        currentSocket.close();
      } catch {
        // Already closed.
      }
    }
    if (hostEl) hostEl.replaceChildren();
    if (reason !== null) disconnectReason = reason;
    status = "disconnected";
    setVncConnectionState(tab.id, "disconnected");
  }

  async function connect(): Promise<void> {
    if (destroyed) return;
    teardownConnection(null);
    const attempt = ++connectAttempt;
    disconnectReason = null;
    desktopName = null;
    status = "connecting";
    setVncConnectionState(tab.id, "connecting");

    if (clientDetached()) {
      disconnectReason = "Client session detached";
      status = "disconnected";
      setVncConnectionState(tab.id, "disconnected");
      return;
    }

    let RfbCtor;
    try {
      RfbCtor = await loadVncRfb();
    } catch (err) {
      if (destroyed || attempt !== connectAttempt) return;
      disconnectReason = `Could not load VNC client: ${(err as Error)?.message ?? String(err)}`;
      status = "disconnected";
      setVncConnectionState(tab.id, "disconnected");
      return;
    }

    if (destroyed || attempt !== connectAttempt || !hostEl) return;

    let socket: WebSocket;
    try {
      // Use binary frames without requesting a subprotocol. The gateway
      // completes the browser upgrade before negotiating upstream.
      socket = createSocket(vncWsUrl(tab.target, sessionWindowId()));
    } catch (err) {
      disconnectReason = (err as Error)?.message ?? "Could not open VNC WebSocket";
      status = "disconnected";
      setVncConnectionState(tab.id, "disconnected");
      return;
    }

    activeSocket = socket;
    let closeDetail: CloseEvent | null = null;
    let securityFailureReason: string | null = null;

    function closeReason(clean: boolean): string {
      if (closeDetail?.code === 4001) return "Session detached";
      return closeDetail?.reason || securityFailureReason ||
        (clean ? "Disconnected" : "Connection closed unexpectedly");
    }

    socket.addEventListener("close", (ev) => {
      if (destroyed || activeSocket !== socket || attempt !== connectAttempt) return;
      closeDetail = ev;
      // Browsers can drain microtasks between listeners. Wait a task for
      // noVNC's onclose unless the transport cleared it during detach.
      closeFallback = window.setTimeout(() => {
        if (destroyed || activeSocket !== socket || attempt !== connectAttempt) return;
        teardownConnection(closeReason(ev.wasClean));
      }, 0);
    });

    let instance: VncRfbInstance;
    try {
      instance = new RfbCtor(hostEl, socket, { shared: true });
    } catch (err) {
      try {
        socket.close();
      } catch {
        // Ignore close failure.
      }
      activeSocket = null;
      disconnectReason = (err as Error)?.message ?? "Could not initialize VNC session";
      status = "disconnected";
      setVncConnectionState(tab.id, "disconnected");
      return;
    }

    rfb = instance;
    instance.background = "transparent";
    instance.scaleViewport = tab.scaleMode === "fit";
    instance.clipViewport = false;
    instance.viewOnly = tab.viewOnly;
    instance.focusOnClick = true;

    instance.addEventListener("connect", () => {
      if (destroyed || attempt !== connectAttempt) return;
      clearCredentials();
      disconnectReason = null;
      status = "connected";
      setVncConnectionState(tab.id, "connected");
      void tick().then(() => focusInputSurface());
    });

    instance.addEventListener("disconnect", (ev) => {
      if (destroyed || attempt !== connectAttempt) return;
      window.clearTimeout(closeFallback);
      closeFallback = undefined;
      const detail = (ev as CustomEvent<{ clean?: boolean }>).detail;
      releaseAllModifiers(false);
      clearCredentials();
      rfb = null;
      activeSocket = null;
      disconnectReason = closeReason(detail?.clean === true);
      status = "disconnected";
      setVncConnectionState(tab.id, "disconnected");
    });

    instance.addEventListener("credentialsrequired", (ev) => {
      if (destroyed || attempt !== connectAttempt) return;
      const detail = (ev as CustomEvent<{ types?: string[] }>).detail;
      credentialTypes = detail?.types?.length ? [...detail.types] : ["password"];
      status = "auth";
      setVncConnectionState(tab.id, "auth");
      void tick().then(() => {
        if (credInputEl && mayFocus(credInputEl)) credInputEl.focus();
      });
    });

    instance.addEventListener("securityfailure", (ev) => {
      if (destroyed || attempt !== connectAttempt) return;
      const detail = (ev as CustomEvent<{ status?: number; reason?: string }>).detail;
      securityFailureReason = detail?.reason?.trim() || "Authentication failed";
    });

    instance.addEventListener("desktopname", (ev) => {
      if (destroyed || attempt !== connectAttempt) return;
      const detail = (ev as CustomEvent<{ name?: string }>).detail;
      desktopName = detail?.name?.trim() || null;
    });

    instance.addEventListener("clipboard", (ev) => {
      if (destroyed || attempt !== connectAttempt) return;
      const detail = (ev as CustomEvent<{ text?: string }>).detail;
      if (tab.viewOnly || !active || !focused || status !== "connected") return;
      const text = detail?.text;
      if (typeof text !== "string" || !text || text.length > MAX_CLIPBOARD_BYTES) return;
      if (new TextEncoder().encode(text).length > MAX_CLIPBOARD_BYTES) return;
      void writeClipboardText(text).catch(() => {});
    });
  }

  function submitCredentials(e: SubmitEvent): void {
    e.preventDefault();
    if (!rfb || status !== "auth") return;
    const payload: { username?: string; password?: string; target?: string } = {};
    if (credentialTypes.includes("username")) payload.username = credUsername;
    if (credentialTypes.includes("password") || credentialTypes.length === 0) {
      payload.password = credPassword;
    }
    if (credentialTypes.includes("target")) payload.target = credTarget;
    clearCredentials();
    status = "connecting";
    setVncConnectionState(tab.id, "connecting");
    rfb.sendCredentials(payload);
  }

  function cancelConnect(): void {
    teardownConnection("Cancelled");
  }

  function onWindowBlur(): void {
    releaseAllModifiers(true);
  }

  function onVisibilityChange(): void {
    if (document.visibilityState !== "visible") releaseAllModifiers(true);
  }

  function onOverlayContextMenu(e: MouseEvent): void {
    e.preventDefault();
    menu?.openAtCursor(e.clientX, e.clientY);
  }

  function doReconnect(): void {
    menu?.close();
    void connect();
  }

  function doCtrlAltDel(): void {
    menu?.close();
    sendCtrlAltDel();
  }

  function doPaste(): void {
    menu?.close();
    void pasteClipboard();
  }

  function doToggleKeyBar(): void {
    menu?.close();
    toggleVncKeyBar(tab.id);
  }

  function doSetScale(mode: "fit" | "actual"): void {
    menu?.close();
    setVncScaleMode(tab.id, mode);
  }

  function doToggleViewOnly(): void {
    menu?.close();
    toggleVncViewOnly(tab.id);
  }

  function doFlip(): void {
    menu?.close();
    flipHybrid(paneId);
  }

  function doClose(): void {
    menu?.close();
    void closeTab(paneId, tab.id);
  }

  function doOpenCommands(e: MouseEvent): void {
    const row = e.currentTarget as Element;
    menu?.close();
    openCommandLauncherFromMenu(row, focusInputSurface);
  }

  $effect(() => {
    const scaleFit = tab.scaleMode === "fit";
    const viewOnly = tab.viewOnly;
    untrack(() => {
      if (rfb) {
        rfb.scaleViewport = scaleFit;
        rfb.clipViewport = false;
        // noVNC stops accepting key-up events as soon as viewOnly is set.
        if (viewOnly) releaseAllModifiers(true);
        rfb.viewOnly = viewOnly;
      }
      if (viewOnly) {
        if (softKeyboardOpen) {
          mobileInputEl?.blur();
          softKeyboardOpen = false;
        }
      }
    });
  });

  $effect(() => {
    if (!active || !focused || appInputBlocked() || modalDialogOpen()) {
      untrack(() => releaseAllModifiers(true));
      return;
    }
    const pulse = tabFocusPulse.value;
    if (pulse !== lastFocusPulse) {
      lastFocusPulse = pulse;
      untrack(() => void tick().then(() => focusInputSurface()));
    }
  });

  // Consume tab-title right-clicks forwarded by Pane.svelte through the shared
  // tab-menu bus.
  $effect(() => {
    if (tabMenu.openForTabId !== tab.id || !tabMenu.anchor || !menu) return;
    const { left, top } = tabMenu.anchor;
    closeTabMenu();
    menu.openAtCursor(left, top);
  });

  // Keep `side` referenced so prop changes do not trigger unused-prop warnings.
  $effect(() => {
    void side;
  });

  onMount(() => {
    touchHost = isMobileTouchHost();
    const unregister = registerVncController(tab.id, {
      reconnect: () => void connect(),
      disconnect: () => teardownConnection("Disconnected"),
      sendCtrlAltDel,
      pasteClipboard,
    });
    window.addEventListener("blur", onWindowBlur);
    document.addEventListener("visibilitychange", onVisibilityChange);
    const unsubscribe = onClientDetached(() => teardownConnection("Session detached"));
    void connect();
    return () => {
      unsubscribe();
      destroyed = true;
      window.removeEventListener("blur", onWindowBlur);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      teardownConnection(null);
      unregister();
    };
  });

  onDestroy(() => {
    destroyed = true;
  });
</script>

<div
  class="vnc-tab"
  class:active
  class:actual-scale={tab.scaleMode === "actual"}
  data-vnc-tab-id={tab.id}
  data-vnc-status={status}
  role="tabpanel"
  aria-label={desktopName ? privateText(`${displayTarget} (${desktopName})`, "VNC") : displayTarget}
  aria-hidden={!active}
>
  <HamburgerMenu
    bind:this={menu}
    bind:open={menuOpen}
    showTrigger={false}
    width={230}
    height={menuHeight}
  >
    <li>
      <button role="menuitem" onclick={doReconnect}>
        <RefreshCw size={16} strokeWidth={1.75} aria-hidden="true" />
        <span class="menu-row-label">{commandTitle("app.vnc.reconnect")}</span>
      </button>
    </li>
    <li>
      <button
        role="menuitem"
        disabled={tab.viewOnly || status !== "connected"}
        onclick={doCtrlAltDel}
      >
        <KeyRound size={16} strokeWidth={1.75} aria-hidden="true" />
        <span class="menu-row-label">{commandTitle("app.vnc.ctrlAltDel")}</span>
      </button>
    </li>
    <li>
      <button
        role="menuitem"
        disabled={tab.viewOnly || status !== "connected"}
        onclick={doPaste}
      >
        <ClipboardPaste size={16} strokeWidth={1.75} aria-hidden="true" />
        <span class="menu-row-label">{commandTitle("app.vnc.paste")}</span>
      </button>
    </li>
    <li class="sep" role="separator"></li>
    <li>
      <button
        role="menuitemcheckbox"
        aria-checked={tab.keyBarOpen}
        onclick={doToggleKeyBar}
      >
        {#if tab.keyBarOpen}
          <Check size={16} strokeWidth={2} aria-hidden="true" />
        {:else}
          <Keyboard size={16} strokeWidth={1.75} aria-hidden="true" />
        {/if}
        <span class="menu-row-label">{commandTitle("app.vnc.keyBar")}</span>
      </button>
    </li>
    <li>
      <button
        role="menuitemradio"
        aria-checked={tab.scaleMode === "fit"}
        onclick={() => doSetScale("fit")}
      >
        {#if tab.scaleMode === "fit"}
          <Check size={16} strokeWidth={2} aria-hidden="true" />
        {:else}
          <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
        {/if}
        <span class="menu-row-label">Fit to pane</span>
      </button>
    </li>
    <li>
      <button
        role="menuitemradio"
        aria-checked={tab.scaleMode === "actual"}
        onclick={() => doSetScale("actual")}
      >
        {#if tab.scaleMode === "actual"}
          <Check size={16} strokeWidth={2} aria-hidden="true" />
        {:else}
          <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
        {/if}
        <span class="menu-row-label">Actual size (1:1)</span>
      </button>
    </li>
    <li>
      <button
        role="menuitemcheckbox"
        aria-checked={tab.viewOnly}
        onclick={doToggleViewOnly}
      >
        {#if tab.viewOnly}
          <Check size={16} strokeWidth={2} aria-hidden="true" />
        {:else}
          <Eye size={16} strokeWidth={1.75} aria-hidden="true" />
        {/if}
        <span class="menu-row-label">{commandTitle("app.vnc.viewOnly")}</span>
      </button>
    </li>
    <li class="sep" role="separator"></li>
    {#if panesHaveSides()}
      <li>
        <button role="menuitem" onclick={doFlip}>
          <Settings2 size={16} strokeWidth={1.75} aria-hidden="true" />
          <span class="menu-row-label">{commandTitle("app.pane.flip")}</span>
          <span class="menu-row-chord">{chordLabel("app.pane.flip")}</span>
        </button>
      </li>
    {/if}
    <li>
      <button role="menuitem" onclick={doClose}>
        <X size={16} strokeWidth={1.75} aria-hidden="true" />
        <span class="menu-row-label">{commandTitle("app.tab.close")}</span>
        <span class="menu-row-chord">{chordLabel("app.tab.close")}</span>
      </button>
    </li>
    <li class="sep" role="separator"></li>
    <li>
      <button role="menuitem" onclick={doOpenCommands}>
        <CommandIcon size={16} strokeWidth={1.75} aria-hidden="true" />
        <span class="menu-row-label">{launcherLabel}</span>
        <span class="menu-row-chord">{chordLabel("app.launcher.toggle")}</span>
      </button>
    </li>
  </HamburgerMenu>

  <div class="vnc-main">
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="vnc-host"
      bind:this={hostEl}
      onkeydowncapture={onHostKeydownCapture}
      onkeyupcapture={onHostKeyupCapture}
    ></div>

    {#if touchHost}
      <textarea
        bind:this={mobileInputEl}
        class="vnc-mobile-input"
        aria-label="VNC mobile keyboard input"
        autocomplete="off"
        autocapitalize="off"
        spellcheck="false"
        tabindex="-1"
        onfocus={() => {
          softKeyboardOpen = true;
        }}
        onblur={() => {
          softKeyboardOpen = false;
        }}
        oninput={onMobileInput}
        onkeydown={onMobileKeydown}
      ></textarea>
    {/if}

    {#if status === "connecting"}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div class="vnc-overlay" role="status" oncontextmenu={onOverlayContextMenu}>
        <div class="vnc-card">
          <span class="vnc-spinner" aria-hidden="true"></span>
          <div class="vnc-card-title">Connecting to {displayTarget}</div>
          <div class="vnc-card-actions">
            <button type="button" class="vnc-btn" onclick={cancelConnect}>Cancel</button>
          </div>
        </div>
      </div>
    {:else if status === "auth"}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div class="vnc-overlay" role="dialog" tabindex="-1" aria-label="VNC authentication" oncontextmenu={onOverlayContextMenu}>
        <form class="vnc-card vnc-auth-form" onsubmit={submitCredentials}>
          <div class="vnc-card-title">VNC authentication</div>
          <div class="vnc-card-subtitle">{displayTarget}</div>
          {#if credentialTypes.includes("username")}
            <label class="vnc-field">
              <span>Username</span>
              <input
                bind:this={credInputEl}
                type="text"
                autocomplete="off"
                autocapitalize="off"
                spellcheck="false"
                bind:value={credUsername}
                required
              />
            </label>
          {/if}
          {#if credentialTypes.includes("password") || credentialTypes.length === 0}
            <label class="vnc-field">
              <span>Password</span>
              {#if !credentialTypes.includes("username")}
                <input
                  bind:this={credInputEl}
                  type="password"
                  autocomplete="off"
                  bind:value={credPassword}
                  required
                />
              {:else}
                <input
                  type="password"
                  autocomplete="off"
                  bind:value={credPassword}
                  required
                />
              {/if}
            </label>
          {/if}
          {#if credentialTypes.includes("target")}
            <label class="vnc-field">
              <span>Target</span>
              <input
                type="text"
                autocomplete="off"
                spellcheck="false"
                bind:value={credTarget}
                required
              />
            </label>
          {/if}
          <div class="vnc-card-actions">
            <button type="button" class="vnc-btn" onclick={cancelConnect}>Cancel</button>
            <button type="submit" class="vnc-btn primary">Connect</button>
          </div>
        </form>
      </div>
    {:else if status === "disconnected"}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div class="vnc-overlay" role="status" oncontextmenu={onOverlayContextMenu}>
        <div class="vnc-card">
          <div class="vnc-card-icon" aria-hidden="true">
            <Monitor size={24} strokeWidth={1.6} />
          </div>
          <div class="vnc-card-title">{privateText(disconnectReason || "Disconnected", "Disconnected")}</div>
          <div class="vnc-card-subtitle">{displayTarget}</div>
          <div class="vnc-card-actions">
            <button type="button" class="vnc-btn primary" onclick={doReconnect}>Reconnect</button>
            <button type="button" class="vnc-btn" onclick={doClose}>Close tab</button>
          </div>
        </div>
      </div>
    {/if}
  </div>

  {#if showKeyBar}
    <VncKeyBar
      {modifiers}
      bind:fnOpen
      viewOnly={tab.viewOnly || status !== "connected"}
      {touchHost}
      {softKeyboardOpen}
      onToggleModifier={toggleModifier}
      onKey={handleBarKey}
      onCtrlAltDel={sendCtrlAltDel}
      onPaste={() => void pasteClipboard()}
      onToggleSoftKeyboard={touchHost ? toggleSoftKeyboard : undefined}
    />
  {/if}
</div>

<style>
  .vnc-tab {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    background: var(--bg);
    color: var(--text);
    visibility: hidden;
    pointer-events: none;
  }

  .vnc-tab.active {
    visibility: visible;
    pointer-events: auto;
  }

  .vnc-main {
    position: relative;
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    overflow: hidden;
    background: var(--bg);
  }

  .vnc-host {
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    overflow: hidden;
    touch-action: none;
  }

  .vnc-tab.actual-scale .vnc-host {
    overflow: auto;
  }

  .vnc-host :global(> div) {
    width: 100%;
    height: 100%;
  }

  .vnc-mobile-input {
    position: fixed;
    left: -9999px;
    top: 0;
    width: 1px;
    height: 1px;
    opacity: 0;
    border: 0;
    padding: 0;
    resize: none;
    pointer-events: none;
  }

  .vnc-overlay {
    position: absolute;
    inset: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 1.5rem;
    background: color-mix(in srgb, var(--bg) 88%, transparent);
  }

  .vnc-card {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 10px;
    width: min(360px, 100%);
    padding: 20px 22px;
    border: 1px solid var(--border);
    border-radius: 10px;
    background: var(--bg-card);
    color: var(--text);
    text-align: center;
    box-shadow: 0 8px 28px rgba(0, 0, 0, 0.24);
  }

  .vnc-auth-form {
    align-items: stretch;
    text-align: left;
  }

  .vnc-card-icon {
    color: var(--text-secondary);
  }

  .vnc-card-title {
    font-size: 14px;
    font-weight: 600;
    overflow-wrap: anywhere;
  }

  .vnc-card-subtitle {
    font-size: 12px;
    color: var(--text-secondary);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    overflow-wrap: anywhere;
  }

  .vnc-field {
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: 12px;
    color: var(--text-secondary);
  }

  .vnc-field input {
    padding: 6px 8px;
    border: 1px solid var(--border);
    border-radius: 6px;
    background: var(--bg);
    color: var(--text);
    font: inherit;
    font-size: 13px;
    outline: none;
  }

  .vnc-field input:focus {
    border-color: var(--link);
  }

  .vnc-card-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 4px;
  }

  .vnc-btn {
    padding: 6px 12px;
    border: 1px solid var(--btn-border);
    border-radius: 6px;
    background: var(--btn-bg);
    color: var(--text);
    font: inherit;
    font-size: 12.5px;
    font-weight: 500;
    cursor: pointer;
  }

  .vnc-btn:hover {
    border-color: var(--btn-hover);
    background: var(--hover-bg);
  }

  .vnc-btn.primary {
    border-color: var(--link);
    background: var(--link);
    color: #ffffff;
  }

  .vnc-btn.primary:hover {
    opacity: 0.92;
  }

  .vnc-spinner {
    width: 22px;
    height: 22px;
    border: 2px solid var(--border);
    border-top-color: var(--link);
    border-radius: 50%;
    animation: vnc-spin 0.8s linear infinite;
  }

  @keyframes vnc-spin {
    to {
      transform: rotate(360deg);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .vnc-spinner {
      animation: none;
    }
  }
</style>
