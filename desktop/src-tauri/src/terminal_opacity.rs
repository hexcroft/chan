//! The desktop's terminal background opacity: the `terminal.background_opacity`
//! key of the desktop's own `server.toml`, which every terminal tab the
//! desktop shows paints with, whatever tenant its window is on. A page reads
//! the value once at load through [`terminal_background_opacity`], writes the
//! Settings slider through [`set_terminal_background_opacity`] and follows
//! [`EVENT`] for every later change, whether a window's slider or a `chan
//! config set` outside the desktop wrote the file: the embedded server's
//! config watch hands every `server.toml` change to [`config_hook`].
//!
//! The desktop writes the file the way `chan config set` does rather than
//! through a tenant's `PATCH /api/config`: the clamp is the same constant,
//! the config watch refreshes every mounted local tenant and calls the hook,
//! and no tenant needs to be mounted for a write.

use std::path::PathBuf;
use std::sync::Arc;

use chan_server::{clamp_terminal_background_opacity, ServerConfig};
use serde::Serialize;
use tauri::{Emitter, Manager, State};

use crate::AppState;

/// The event every window receives when the desktop's value changes, with a
/// [`Payload`].
pub(crate) const EVENT: &str = "terminal-background-opacity";

/// The event's payload: the percent every terminal tab paints with.
#[derive(Debug, Clone, Serialize)]
struct Payload {
    percent: u32,
}

/// The desktop's `server.toml`: the file `ServerConfig::load` reads and
/// `chan config set` writes.
fn server_toml() -> PathBuf {
    chan_workspace::paths::config_dir().join("server.toml")
}

/// The desktop's own value, clamped; a file it cannot read gives the default.
pub(crate) fn read() -> u32 {
    ServerConfig::read_terminal_background_opacity(&server_toml())
}

/// Store the desktop's own value and answer the clamped one. The refusal is
/// the store's message, which names the failed step and the file, without the
/// error kind's prefix.
pub(crate) fn write(percent: u32) -> Result<u32, String> {
    ServerConfig::store_terminal_background_opacity(&server_toml(), percent).map_err(|e| match e {
        chan_server::Error::Config(message) => message,
        e => e.to_string(),
    })
}

/// Tell every window the value, once per distinct value. The hook runs on
/// every `server.toml` event, the desktop's own write included, which the
/// command that wrote it has already announced; the dedupe keeps that from
/// reaching the windows twice.
pub(crate) fn publish<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    percent: u32,
) {
    let percent = clamp_terminal_background_opacity(percent);
    {
        let mut last = state
            .terminal_background_opacity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *last == Some(percent) {
            return;
        }
        *last = Some(percent);
    }
    if let Err(e) = app.emit(EVENT, Payload { percent }) {
        tracing::warn!(error = %e, "publishing terminal.background_opacity failed");
    }
}

/// The embedded server's hook: every change of the desktop's `server.toml`
/// reaches the windows as the value they paint with.
pub(crate) fn config_hook(app: tauri::AppHandle) -> chan_server::ServerConfigHook {
    Arc::new(move |cfg: &ServerConfig| {
        let state = app.state::<Arc<AppState>>();
        publish(&app, &state, cfg.terminal.background_opacity);
    })
}

/// The desktop's value, for a window's first paint.
#[tauri::command]
pub(crate) fn terminal_background_opacity() -> u32 {
    read()
}

/// Store the Settings slider's value and tell every window; answers the
/// clamped value the page applies.
#[tauri::command]
pub(crate) fn set_terminal_background_opacity(
    app: tauri::AppHandle,
    state: State<Arc<AppState>>,
    percent: u32,
) -> Result<u32, String> {
    let percent = write(percent)?;
    publish(&app, &state, percent);
    Ok(percent)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;

    use tauri::Listener;

    use crate::config::ConfigStore;

    #[test]
    fn publish_emits_once_per_distinct_value() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = AppState::with_store(store);
        let app = tauri::test::mock_app();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        app.listen_any(EVENT, move |event| {
            sink.lock().unwrap().push(event.payload().to_string());
        });

        publish(app.handle(), &state, 80);
        publish(app.handle(), &state, 80);
        publish(app.handle(), &state, 90);
        publish(app.handle(), &state, 120);

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                r#"{"percent":80}"#.to_string(),
                r#"{"percent":90}"#.to_string(),
                r#"{"percent":100}"#.to_string(),
            ],
            "a second publish of the same value is silent and the payload is clamped"
        );
    }
}
