// The launcher's desktop bridge inside a chan window. The launcher is a
// webview chan-desktop places inside the window itself, outside Tauri, so it
// has no Tauri IPC. This script gives the launcher the two calls its desktop
// module makes, `__TAURI__.core.invoke` and `__TAURI__.event.listen`, over the
// webview's own message channel (`window.ipc`). chan-desktop answers an invoke
// through `__chanLauncherHost.settle` and delivers an event through
// `__chanLauncherHost.emit`; launcher_panel.rs owns both ends and the command
// list.
(() => {
  if (window.__chanLauncherHost) return;
  // Mint one token per document so async settlements from an earlier launcher
  // load cannot collide with a reloaded document's reset sequence counter.
  const docToken =
    typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
      ? crypto.randomUUID()
      : String(Date.now()) + "-" + String(Math.random());
  const TRACKED_EVENTS = new Set(["desktop-update-ready", "launcher-notice"]);
  const pending = new Map();
  const listeners = new Map();
  let seq = 0;
  window.__chanLauncherHost = {
    settle(token, id, ok, value) {
      if (token !== docToken) return;
      const call = pending.get(id);
      if (!call) return;
      pending.delete(id);
      if (ok) call.resolve(value);
      else call.reject(value);
    },
    emit(event, payload) {
      const handlers = listeners.get(event);
      if (!handlers || handlers.size === 0) return 0;
      let delivered = 0;
      for (const handler of Array.from(handlers.values())) {
        try {
          handler({ event, payload });
          delivered += 1;
        } catch (err) {
          console.error('[chan] launcher event ' + event + ' handler failed:', err);
        }
      }
      return delivered;
    },
    deliver(expectedToken, events) {
      if (!Boolean(expectedToken && expectedToken === docToken)) return false;
      if (!Array.isArray(events) || events.length === 0) return false;
      for (const item of events) {
        if (!item || typeof item.event !== "string") return false;
        if ((listeners.get(item.event)?.size ?? 0) === 0) return false;
      }
      for (const item of events) {
        if (window.__chanLauncherHost.emit(item.event, item.payload) <= 0) {
          return false;
        }
      }
      return true;
    },
  };
  function invoke(cmd, args) {
    return new Promise((resolve, reject) => {
      const id = ++seq;
      pending.set(id, { resolve, reject });
      try {
        window.ipc.postMessage(
          JSON.stringify({ id, docToken, cmd, args: args === undefined ? null : args })
        );
      } catch (err) {
        pending.delete(id);
        reject(String(err));
      }
    });
  }
  function listen(event, handler) {
    let handlers = listeners.get(event);
    if (!handlers) {
      handlers = new Map();
      listeners.set(event, handlers);
    }
    const prevSize = handlers.size;
    const id = ++seq;
    handlers.set(id, handler);
    if (TRACKED_EVENTS.has(event) && prevSize === 0 && handlers.size === 1) {
      try {
        window.ipc.postMessage(
          JSON.stringify({ id: 0, docToken, cmd: "__chan_launcher_event_subscribed", event })
        );
      } catch (err) {
        console.error('[chan] launcher subscribe notice failed:', err);
      }
    }
    return Promise.resolve(() => {
      const removed = handlers.delete(id);
      if (removed && TRACKED_EVENTS.has(event) && handlers.size === 0) {
        try {
          window.ipc.postMessage(
            JSON.stringify({ id: 0, docToken, cmd: "__chan_launcher_event_unsubscribed", event })
          );
        } catch (err) {
          console.error('[chan] launcher unsubscribe notice failed:', err);
        }
      }
    });
  }
  window.__TAURI__ = { core: { invoke }, event: { listen } };
})();
