//! Actual native visibility and live process-owned terminal counts.
//!
//! Hide and older callers use the refusal rule; managed native closes use
//! the same reading to prepare and recheck a Close and Quit decision before
//! any discard. Hidden, buried and About surfaces do not keep a shown window.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Manager, Runtime};

use crate::AppState;

/// What a gesture does to its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gesture {
    /// Bury the window: its terminals stay warm, but only while chan runs.
    Hide,
    /// Destroy the window: its own terminals end with it, by the user's
    /// choice (or `--force`).
    Close,
}

/// What the rule needs to know about the running desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reading {
    /// Shown windows other than the gesture's own that keep chan running.
    pub others_shown: usize,
    /// Live terminal sessions of the library, across every tenant.
    pub live: usize,
    /// Live terminal sessions the gesture's own window owns.
    pub own: usize,
}

/// Reserved `(label, token)` pairs returned by [`LastWindowState::check_and_reserve_close_set`].
pub(crate) type CloseSetEntries = Vec<(String, u64)>;

/// Tracks native window labels whose close or hide has been admitted under the
/// last-window guard but whose `Destroyed` event has not yet settled.
///
/// Each reservation mints a unique token so overlapping or re-incarnated close
/// paths for the same label can roll back only their own reservation, while
/// [`clear_label`](Self::clear_label) removes the label once the native window
/// is destroyed or rebuilt.
#[derive(Debug, Default)]
pub(crate) struct LastWindowState {
    pending_closing_labels: HashMap<String, HashSet<u64>>,
    next_token: u64,
}

impl LastWindowState {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Reserve `label` as closing or hiding and return a unique token for this
    /// reservation.
    pub(crate) fn reserve_closing(&mut self, label: &str) -> u64 {
        let token = self.next_token.wrapping_add(1).max(1);
        self.next_token = token;
        self.pending_closing_labels
            .entry(label.to_string())
            .or_default()
            .insert(token);
        token
    }

    /// Release a single reservation `(label, token)` without disturbing any
    /// other reservation held for `label`.
    pub(crate) fn release_reservation(&mut self, label: &str, token: u64) {
        let empty = match self.pending_closing_labels.get_mut(label) {
            Some(tokens) => {
                tokens.remove(&token);
                tokens.is_empty()
            }
            None => false,
        };
        if empty {
            self.pending_closing_labels.remove(label);
        }
    }

    /// Drop every pending reservation for `label`, called when its native
    /// window finishes destroying or is replaced by a fresh build.
    pub(crate) fn clear_label(&mut self, label: &str) {
        self.pending_closing_labels.remove(label);
    }

    /// Every label that currently holds at least one unsettled close or hide
    /// reservation.
    pub(crate) fn pending_labels(&self) -> HashSet<String> {
        self.pending_closing_labels
            .iter()
            .filter(|(_, tokens)| !tokens.is_empty())
            .map(|(label, _)| label.clone())
            .collect()
    }

    fn contains(&self, label: &str) -> bool {
        self.pending_closing_labels
            .get(label)
            .is_some_and(|tokens| !tokens.is_empty())
    }

    fn contains_excluding(&self, label: &str, own_entries: &[(String, u64)]) -> bool {
        self.pending_closing_labels
            .get(label)
            .is_some_and(|tokens| {
                tokens.iter().any(|token| {
                    !own_entries
                        .iter()
                        .any(|(own_label, own_token)| own_label == label && own_token == token)
                })
            })
    }

    /// Compute the last-window reading for `label` against `shown`, treating
    /// both `buried` and already-reserved closing labels as put away.
    pub(crate) fn reading_for(
        &self,
        shown: &[String],
        buried: &HashSet<String>,
        label: &str,
        live: usize,
        own: usize,
    ) -> Option<Reading> {
        let effective: HashSet<&str> = shown
            .iter()
            .map(String::as_str)
            .filter(|candidate| {
                keeps_chan_running(candidate)
                    && !buried.contains(*candidate)
                    && !self.contains(candidate)
            })
            .collect();
        if !effective.contains(label) {
            return None;
        }
        Some(Reading {
            others_shown: effective.len() - 1,
            live,
            own,
        })
    }

    /// Compute the last-window reading when closing or hiding every label in
    /// `closing` simultaneously against `shown`, treating both `buried` and
    /// already-reserved closing labels from concurrent operations as put away.
    pub(crate) fn reading_for_set(
        &self,
        shown: &[String],
        buried: &HashSet<String>,
        closing: &[String],
        live: usize,
        own: usize,
    ) -> Option<Reading> {
        self.reading_for_set_excluding_reservation(shown, buried, closing, &[], live, own)
    }

    /// Compute the last-window reading when closing or hiding every label in
    /// `closing` simultaneously against `shown`, treating `buried` and any
    /// reservation in `pending_closing_labels` whose `(label, token)` is not in
    /// `own_entries` as put away.
    pub(crate) fn reading_for_set_excluding_reservation(
        &self,
        shown: &[String],
        buried: &HashSet<String>,
        closing: &[String],
        own_entries: &[(String, u64)],
        live: usize,
        own: usize,
    ) -> Option<Reading> {
        let closing_set: HashSet<&str> = closing.iter().map(String::as_str).collect();
        let effective: HashSet<&str> = shown
            .iter()
            .map(String::as_str)
            .filter(|candidate| {
                keeps_chan_running(candidate)
                    && !buried.contains(*candidate)
                    && !self.contains_excluding(candidate, own_entries)
            })
            .collect();
        let closing_shown_count = effective
            .iter()
            .filter(|candidate| closing_set.contains(**candidate))
            .count();
        if closing_shown_count == 0 {
            return None;
        }
        Some(Reading {
            others_shown: effective.len() - closing_shown_count,
            live,
            own,
        })
    }

    /// Atomically evaluate [`refusal`] against `buried U pending_closing_labels`
    /// and reserve `label` when allowed. Returns the reading observed before
    /// reserving (`None` if `label` was not counted as shown) and the minted
    /// reservation token.
    pub(crate) fn check_and_reserve_close(
        &mut self,
        shown: &[String],
        buried: &HashSet<String>,
        label: &str,
        gesture: Gesture,
        live: usize,
        own: usize,
    ) -> Result<(Option<Reading>, u64), String> {
        let reading = self.reading_for(shown, buried, label, live, own);
        if let Some(reading) = reading {
            let skip_refusal = gesture == Gesture::Hide && label.starts_with("control-terminal-");
            if !skip_refusal {
                if let Some(sentence) = refusal(gesture, &reading) {
                    return Err(sentence);
                }
            }
        }
        let token = self.reserve_closing(label);
        Ok((reading, token))
    }

    /// Atomically evaluate [`refusal`] for closing all `labels` together
    /// against `buried U pending_closing_labels` and reserve every unique label
    /// in `labels` when allowed.
    pub(crate) fn check_and_reserve_close_set(
        &mut self,
        shown: &[String],
        buried: &HashSet<String>,
        labels: &[String],
        gesture: Gesture,
        live: usize,
        own: usize,
    ) -> Result<(Option<Reading>, CloseSetEntries), String> {
        let reading = self.reading_for_set(shown, buried, labels, live, own);
        if let Some(reading) = reading {
            let skip_refusal = gesture == Gesture::Hide
                && !labels.is_empty()
                && labels
                    .iter()
                    .all(|label| label.starts_with("control-terminal-"));
            if !skip_refusal {
                if let Some(sentence) = refusal(gesture, &reading) {
                    return Err(sentence);
                }
            }
        }
        let mut unique_labels: Vec<String> = labels.to_vec();
        unique_labels.sort();
        unique_labels.dedup();
        let tokens = unique_labels
            .into_iter()
            .map(|label| {
                let token = self.reserve_closing(&label);
                (label, token)
            })
            .collect();
        Ok((reading, tokens))
    }
}

/// RAII guard for a multi-label reservation in [`LastWindowState`].
///
/// Dropping an uncommitted guard immediately releases every `(label, token)` so
/// cancelled, refused, or reinventory paths leave no stale entries behind.
/// Calling [`commit_awaiting_destroy_for`](Self::commit_awaiting_destroy_for)
/// retains only the labels whose native destruction was actually committed (so
/// `on_destroyed` clears them via [`LastWindowState::clear_label`]) and
/// immediately releases every other reserved label.
#[derive(Debug)]
pub(crate) struct CloseSetReservation {
    gate: Arc<Mutex<LastWindowState>>,
    entries: Vec<(String, u64)>,
    committed_awaiting_destroy: bool,
}

impl CloseSetReservation {
    pub(crate) fn new(gate: Arc<Mutex<LastWindowState>>, entries: Vec<(String, u64)>) -> Self {
        Self {
            gate,
            entries,
            committed_awaiting_destroy: false,
        }
    }

    /// The `(label, token)` pairs currently held by this reservation.
    pub(crate) fn entries(&self) -> &[(String, u64)] {
        &self.entries
    }

    /// Disarm automatic rollback for every reserved label: each one's native
    /// destruction is committed and `on_destroyed` clears it.
    pub(crate) fn commit_awaiting_destroy(&mut self) {
        self.committed_awaiting_destroy = true;
    }

    /// Disarm automatic rollback for labels in `committed_labels` and
    /// immediately release any reserved label that is not being destroyed.
    pub(crate) fn commit_awaiting_destroy_for(&mut self, committed_labels: &[String]) {
        let committed: HashSet<&str> = committed_labels.iter().map(String::as_str).collect();
        let mut retained = Vec::new();
        let mut to_release = Vec::new();
        for (label, token) in std::mem::take(&mut self.entries) {
            if committed.contains(label.as_str()) {
                retained.push((label, token));
            } else {
                to_release.push((label, token));
            }
        }
        if !to_release.is_empty() {
            let mut guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            for (label, token) in to_release {
                guard.release_reservation(&label, token);
            }
        }
        self.entries = retained;
        self.committed_awaiting_destroy = true;
    }
}

impl Drop for CloseSetReservation {
    fn drop(&mut self) {
        if !self.committed_awaiting_destroy && !self.entries.is_empty() {
            let mut guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            for (label, token) in self.entries.drain(..) {
                guard.release_reservation(&label, token);
            }
        }
    }
}

/// RAII guard for a reservation in [`LastWindowState`].
///
/// Dropping an uncommitted guard immediately releases its `(label, token)` so
/// cancelled, refused, or hide-in-place paths leave no stale entry behind.
/// Calling [`commit_awaiting_destroy`](Self::commit_awaiting_destroy) transfers
/// lifetime ownership to `on_destroyed`, which clears the label once the native
/// window actually disappears.
pub(crate) struct CloseReservation {
    gate: Arc<Mutex<LastWindowState>>,
    label: String,
    token: u64,
    committed_awaiting_destroy: bool,
}

impl CloseReservation {
    pub(crate) fn new(
        gate: Arc<Mutex<LastWindowState>>,
        label: impl Into<String>,
        token: u64,
    ) -> Self {
        Self {
            gate,
            label: label.into(),
            token,
            committed_awaiting_destroy: false,
        }
    }

    /// Disarm automatic rollback on drop because destruction of a live native
    /// webview has been committed and `on_destroyed` will call
    /// [`LastWindowState::clear_label`].
    pub(crate) fn commit_awaiting_destroy(&mut self) {
        self.committed_awaiting_destroy = true;
    }
}

impl Drop for CloseReservation {
    fn drop(&mut self) {
        if !self.committed_awaiting_destroy {
            self.gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release_reservation(&self.label, self.token);
        }
    }
}

/// The refusal for `gesture` on chan's last shown window, or `None` when the
/// gesture may go ahead. With another shown window, chan keeps running and
/// nothing is refused. A hide refuses on any live session, its own window's
/// included, since the hide promised to keep those warm. A close refuses on
/// the sessions it does not end itself.
pub(crate) fn refusal(gesture: Gesture, reading: &Reading) -> Option<String> {
    if reading.others_shown > 0 {
        return None;
    }
    match gesture {
        Gesture::Hide => (reading.live > 0).then(|| {
            format!(
                "this is chan's last shown window: hiding it would quit chan and end {} \
                 running terminal session(s); show or open another window first",
                reading.live
            )
        }),
        Gesture::Close => {
            let others = reading.live.saturating_sub(reading.own);
            (others > 0).then(|| {
                format!(
                    "this is chan's last shown window: closing it would quit chan and end \
                     {others} other running terminal session(s); show or open another \
                     window first"
                )
            })
        }
    }
}

/// The labels of visible or minimized windows that keep chan running, also
/// while macOS hides the application as a whole:
/// watcher-opened local and devserver windows and control terminals, less the
/// ones the desktop put away ([`put_away`]). The About window is not one:
/// closing it as the last window ends chan with no guard, so it cannot stand
/// in for a shown window.
///
/// Async-worker callers must invoke this through `on_main` so `is_visible`,
/// `is_minimized`, and macOS `app_is_hidden` execute on the main UI thread
/// without blocking a runtime worker.
pub(crate) fn shown_windows<R: Runtime>(app: &AppHandle<R>, state: &AppState) -> Vec<String> {
    shown_windows_excluding(app, &put_away(state))
}

fn shown_windows_excluding<R: Runtime>(app: &AppHandle<R>, gone: &HashSet<String>) -> Vec<String> {
    let app_hidden = crate::single_instance::app_is_hidden(app);
    app.webview_windows()
        .into_iter()
        .filter(|(label, window)| {
            counts_as_shown(
                label,
                gone.contains(label),
                window.is_visible().unwrap_or(false),
                window.is_minimized().unwrap_or(false),
                app_hidden,
            )
        })
        .map(|(label, _)| label)
        .collect()
}

fn counts_as_shown(
    label: &str,
    put_away: bool,
    visible: bool,
    minimized: bool,
    app_hidden: bool,
) -> bool {
    keeps_chan_running(label) && !put_away && (app_hidden || visible || minimized)
}

/// The labels of the windows the desktop put away itself: the buried ones (a
/// buried control terminal is hidden in place, so it is a native window the
/// user cannot see) and the ones whose hide is under way (a flagged hide
/// buries on a later turn of the event loop).
pub(crate) fn put_away(state: &AppState) -> HashSet<String> {
    let mut gone: HashSet<String> = state
        .buried_snapshot()
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    gone.extend(state.silent_hides.lock().unwrap().iter().cloned());
    gone
}

/// [`put_away`] unioned with labels already reserved in `pending`.
pub(crate) fn put_away_with_pending(
    state: &AppState,
    pending: &LastWindowState,
) -> HashSet<String> {
    let mut gone = put_away(state);
    gone.extend(pending.pending_labels());
    gone
}

pub(crate) fn keeps_chan_running(label: &str) -> bool {
    crate::serve::is_workspace_webview_label(label) || label.starts_with("control-terminal-")
}

/// Current close consequence from `shown`, the windows that count as shown
/// ([`shown_windows`]): a minimized window or macOS-hidden application still
/// counts as shown; an individually buried or natively hidden window does not.
pub(crate) fn read_close(shown: &[String], state: &AppState, label: &str) -> Option<Reading> {
    if !shown.iter().any(|shown| shown == label) {
        return None;
    }
    let (live, own) = state
        .embedded()
        .map(|embedded| {
            (
                embedded.live_terminal_sessions(),
                own_sessions(state, embedded, label),
            )
        })
        .unwrap_or((0, 0));
    Some(Reading {
        others_shown: shown.len() - 1,
        live,
        own,
    })
}

/// Ask the rule about `gesture` on `label` given an already-collected list of
/// shown window labels, excluding any labels currently reserved in
/// `state.last_window_gate`.
pub(crate) fn check_with_shown(
    shown: &[String],
    state: &AppState,
    label: &str,
    gesture: Gesture,
) -> Result<(), String> {
    let gone = {
        let gate = state
            .last_window_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        put_away_with_pending(state, &gate)
    };
    let effective: Vec<&String> = shown
        .iter()
        .filter(|candidate| !gone.contains(candidate.as_str()))
        .collect();
    if !effective.iter().any(|shown| shown.as_str() == label) {
        return Ok(());
    }
    if gesture == Gesture::Hide && label.starts_with("control-terminal-") {
        return Ok(());
    }
    let Some(embedded) = state.embedded() else {
        return Ok(());
    };
    let own = match gesture {
        Gesture::Hide => 0,
        Gesture::Close => own_sessions(state, embedded, label),
    };
    let reading = Reading {
        others_shown: effective.len() - 1,
        live: embedded.live_terminal_sessions(),
        own,
    };
    match refusal(gesture, &reading) {
        Some(sentence) => Err(sentence),
        None => Ok(()),
    }
}

/// Ask the rule about `gesture` on the native window `label`, reading the
/// running desktop: `Err` carries the sentence the gesture is refused with.
/// A window that is not shown takes no shown window away, and a control
/// terminal's hide keeps its native window, so neither is refused.
pub(crate) fn check<R: Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    label: &str,
    gesture: Gesture,
) -> Result<(), String> {
    let gone = {
        let gate = state
            .last_window_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        put_away_with_pending(state, &gate)
    };
    let shown = shown_windows_excluding(app, &gone);
    check_with_shown(&shown, state, label, gesture)
}

/// The live sessions that end with the native window `label`: a local
/// window's are tagged with its window id, and a control terminal's run in a
/// tenant of its own. A devserver window's sessions live on its devserver and
/// outlast this process.
fn own_sessions(
    state: &AppState,
    embedded: &crate::embedded::EmbeddedServer,
    label: &str,
) -> usize {
    if let Some(window_id) = label.strip_prefix("local::") {
        return embedded.window_terminal_sessions(window_id);
    }
    if let Some(devserver_id) = label.strip_prefix("control-terminal-") {
        let prefix = state
            .control_terminal_runs
            .lock()
            .unwrap()
            .get(devserver_id)
            .map(|run| run.prefix.clone());
        return prefix
            .map(|prefix| embedded.tenant_terminal_sessions(&prefix))
            .unwrap_or(0);
    }
    0
}

/// Atomically check [`refusal`] and reserve `label` under `gate` using a
/// caller-supplied snapshot of shown windows.
pub(crate) fn reserve_with_shown(
    shown: &[String],
    buried: &HashSet<String>,
    state: &AppState,
    gate: &Arc<Mutex<LastWindowState>>,
    label: &str,
    gesture: Gesture,
) -> Result<(Option<Reading>, CloseReservation), String> {
    let mut guard = gate.lock().unwrap_or_else(|e| e.into_inner());
    let mut gone = put_away_with_pending(state, &guard);
    gone.extend(buried.iter().cloned());
    let (live, own) = state
        .embedded()
        .map(|embedded| {
            let own = match gesture {
                Gesture::Hide => 0,
                Gesture::Close => own_sessions(state, embedded, label),
            };
            (embedded.live_terminal_sessions(), own)
        })
        .unwrap_or((0, 0));
    let (reading, token) =
        guard.check_and_reserve_close(shown, &gone, label, gesture, live, own)?;
    drop(guard);
    Ok((
        reading,
        CloseReservation::new(Arc::clone(gate), label, token),
    ))
}

fn own_sessions_for_set(
    state: &AppState,
    embedded: &crate::embedded::EmbeddedServer,
    labels: &[String],
) -> usize {
    let mut seen = HashSet::new();
    let mut total = 0usize;
    for label in labels {
        if seen.insert(label.as_str()) {
            total = total.saturating_add(own_sessions(state, embedded, label));
        }
    }
    total
}

/// The library's live terminal sessions and those that end with closing every
/// label in `labels` together, as a close's [`Reading`] counts them.
pub(crate) fn close_set_sessions(state: &AppState, labels: &[String]) -> (usize, usize) {
    state
        .embedded()
        .map(|embedded| {
            (
                embedded.live_terminal_sessions(),
                own_sessions_for_set(state, embedded, labels),
            )
        })
        .unwrap_or((0, 0))
}

/// Ask the rule about closing or hiding every label in `labels` simultaneously
/// given an already-collected list of shown window labels, excluding any labels
/// currently reserved in `state.last_window_gate`.
pub(crate) fn check_set_with_shown(
    shown: &[String],
    state: &AppState,
    labels: &[String],
    gesture: Gesture,
) -> Result<(), String> {
    let buried = put_away(state);
    let gate = state
        .last_window_gate
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(embedded) = state.embedded() else {
        return Ok(());
    };
    let own = match gesture {
        Gesture::Hide => 0,
        Gesture::Close => own_sessions_for_set(state, embedded, labels),
    };
    let live = embedded.live_terminal_sessions();
    let Some(reading) = gate.reading_for_set(shown, &buried, labels, live, own) else {
        return Ok(());
    };
    let skip_refusal = gesture == Gesture::Hide
        && !labels.is_empty()
        && labels
            .iter()
            .all(|label| label.starts_with("control-terminal-"));
    if skip_refusal {
        return Ok(());
    }
    match refusal(gesture, &reading) {
        Some(sentence) => Err(sentence),
        None => Ok(()),
    }
}

/// Ask the rule about closing or hiding every label in `labels` simultaneously
/// on the running desktop.
pub(crate) fn check_set<R: Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    labels: &[String],
    gesture: Gesture,
) -> Result<(), String> {
    let buried = put_away(state);
    let shown = shown_windows_excluding(app, &buried);
    check_set_with_shown(&shown, state, labels, gesture)
}

/// Atomically check [`refusal`] and reserve every unique label in `labels`
/// under `gate` using a caller-supplied snapshot of shown windows.
pub(crate) fn reserve_set_with_shown(
    shown: &[String],
    buried: &HashSet<String>,
    state: &AppState,
    gate: &Arc<Mutex<LastWindowState>>,
    labels: &[String],
    gesture: Gesture,
) -> Result<(Option<Reading>, CloseSetReservation), String> {
    let mut guard = gate.lock().unwrap_or_else(|e| e.into_inner());
    let mut gone = put_away_with_pending(state, &guard);
    gone.extend(buried.iter().cloned());
    let (live, own) = state
        .embedded()
        .map(|embedded| {
            let own = match gesture {
                Gesture::Hide => 0,
                Gesture::Close => own_sessions_for_set(state, embedded, labels),
            };
            (embedded.live_terminal_sessions(), own)
        })
        .unwrap_or((0, 0));
    let (reading, tokens) =
        guard.check_and_reserve_close_set(shown, &gone, labels, gesture, live, own)?;
    drop(guard);
    Ok((reading, CloseSetReservation::new(Arc::clone(gate), tokens)))
}

/// Atomically check [`refusal`] and reserve every unique label in `labels`
/// under `gate` on the running desktop.
pub(crate) fn reserve_window_set<R: Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    gate: &Arc<Mutex<LastWindowState>>,
    labels: &[String],
    gesture: Gesture,
) -> Result<(Option<Reading>, CloseSetReservation), String> {
    let buried = put_away(state);
    let shown = shown_windows_excluding(app, &buried);
    reserve_set_with_shown(&shown, &buried, state, gate, labels, gesture)
}

/// Atomically check [`refusal`] and reserve `label` under `gate` on the
/// running desktop, returning the pre-reservation reading and an RAII
/// [`CloseReservation`] guard.
pub(crate) fn reserve_window<R: Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    gate: &Arc<Mutex<LastWindowState>>,
    label: &str,
    gesture: Gesture,
) -> Result<(Option<Reading>, CloseReservation), String> {
    let buried = put_away(state);
    let shown = shown_windows_excluding(app, &buried);
    reserve_with_shown(&shown, &buried, state, gate, label, gesture)
}

/// [`check`] for a Tauri command, which reaches the state through the app.
pub(crate) fn check_window<R: Runtime>(
    app: &AppHandle<R>,
    label: &str,
    gesture: Gesture,
) -> Result<(), String> {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    check(app, &state, label, gesture)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tauri::{WebviewUrl, WebviewWindowBuilder};

    fn reading(others_shown: usize, live: usize, own: usize) -> Reading {
        Reading {
            others_shown,
            live,
            own,
        }
    }

    #[test]
    fn minimized_native_windows_count_but_buried_hidden_and_auxiliary_windows_do_not() {
        for label in ["local::w", "lib-owner::w", "control-terminal-owner"] {
            assert!(counts_as_shown(label, false, true, false, false));
            assert!(counts_as_shown(label, false, false, true, false));
            assert!(!counts_as_shown(label, false, false, false, false));
            assert!(!counts_as_shown(label, true, true, false, false));
            assert!(!counts_as_shown(label, true, false, true, false));
        }
        assert!(!counts_as_shown("about", false, true, true, false));
    }

    #[test]
    fn app_hidden_windows_keep_the_last_window_guard_and_exit_decision() {
        for label in ["local::w", "lib-owner::w", "control-terminal-owner"] {
            assert!(counts_as_shown(label, false, false, false, true));
            assert!(counts_as_shown(label, false, false, true, true));
            assert!(!counts_as_shown(label, true, false, false, true));
        }
        assert!(!counts_as_shown("about", false, false, false, true));
    }

    #[test]
    fn a_hide_of_the_last_shown_window_is_refused_while_any_terminal_lives() {
        let sentence = refusal(Gesture::Hide, &reading(0, 3, 0)).expect("refused");
        assert_eq!(
            sentence,
            "this is chan's last shown window: hiding it would quit chan and end 3 \
             running terminal session(s); show or open another window first"
        );
        // The window's own sessions count: the hide promised to keep them.
        assert!(refusal(Gesture::Hide, &reading(0, 1, 1)).is_some());
    }

    #[test]
    fn a_close_of_the_last_shown_window_is_refused_for_the_sessions_it_does_not_end() {
        let sentence = refusal(Gesture::Close, &reading(0, 5, 2)).expect("refused");
        assert_eq!(
            sentence,
            "this is chan's last shown window: closing it would quit chan and end 3 \
             other running terminal session(s); show or open another window first"
        );
        // Its own sessions end by the user's choice, so they alone refuse nothing.
        assert_eq!(refusal(Gesture::Close, &reading(0, 2, 2)), None);
    }

    #[test]
    fn another_shown_window_or_no_live_terminal_refuses_nothing() {
        for gesture in [Gesture::Hide, Gesture::Close] {
            assert_eq!(refusal(gesture, &reading(1, 4, 0)), None, "{gesture:?}");
            assert_eq!(refusal(gesture, &reading(0, 0, 0)), None, "{gesture:?}");
        }
    }

    /// A mock desktop: an app managing `state`, whose embedded host is a real
    /// `WorkspaceHost`, with native windows built by label.
    pub(crate) struct Desk {
        pub app: tauri::App<tauri::test::MockRuntime>,
        pub state: Arc<AppState>,
        _config: tempfile::TempDir,
    }

    impl Desk {
        pub(crate) async fn new() -> Self {
            let config = tempfile::tempdir().expect("config dir");
            let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                config.path().join("config.json"),
            )));
            let state = Arc::new(AppState::with_store(store));
            let library = chan_workspace::Library::open_at(config.path().join("config.toml"))
                .expect("library");
            let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
            assert!(state.embedded.set(embedded).is_ok(), "one embedded server");
            let app = tauri::test::mock_app();
            app.manage(Arc::clone(&state));
            Self {
                app,
                state,
                _config: config,
            }
        }

        pub(crate) fn window(&self, label: &str) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
            WebviewWindowBuilder::new(&self.app, label, WebviewUrl::App("index.html".into()))
                .build()
                .expect("mock webview window")
        }

        pub(crate) fn embedded(&self) -> &crate::embedded::EmbeddedServer {
            self.state.embedded().expect("embedded server")
        }

        /// Mount a control-terminal tenant for `devserver_id` and record it
        /// as that devserver's control run, as the connect flow does.
        pub(crate) async fn control_terminal(&self, devserver_id: &str) -> String {
            let (url, prefix) = self
                .embedded()
                .open_terminal_with_command(crate::embedded::LONG_RUNNING_TEST_COMMAND.into())
                .await
                .expect("control tenant");
            self.state.control_terminal_runs.lock().unwrap().insert(
                devserver_id.to_string(),
                crate::ControlTerminalRun {
                    generation: 1,
                    prefix: prefix.clone(),
                    script_based: true,
                    incarnation: None,
                },
            );
            url
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shown_windows_count_watcher_and_control_windows_less_the_buried_and_about() {
        let desk = Desk::new().await;
        for label in [
            "local::w-a",
            "local::w-b",
            "lib-00ff::w-c",
            "control-terminal-ds",
            "about",
        ] {
            desk.window(label);
        }
        desk.state.bury_window("local::w-b", "B");
        let mut shown = shown_windows(desk.app.handle(), &desk.state);
        shown.sort();
        assert_eq!(
            shown,
            ["control-terminal-ds", "lib-00ff::w-c", "local::w-a"],
            "a buried window and the About window keep no shown window"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_last_shown_local_window_is_counted_against_the_librarys_live_sessions() {
        let desk = Desk::new().await;
        desk.window("local::w-shown");
        desk.window("local::w-hidden");
        desk.state.bury_window("local::w-hidden", "Hidden");
        let handle = desk.app.handle();
        // No live terminal: both gestures behave as before.
        assert_eq!(
            check(handle, &desk.state, "local::w-shown", Gesture::Hide),
            Ok(())
        );
        assert_eq!(
            check(handle, &desk.state, "local::w-shown", Gesture::Close),
            Ok(())
        );

        // A live session of the hidden window, which dies when chan quits.
        let url = desk
            .embedded()
            .open_terminal_with_command("true".into())
            .await
            .unwrap()
            .0;
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-hidden"))
            .await;
        let hide = check(handle, &desk.state, "local::w-shown", Gesture::Hide);
        assert!(
            matches!(&hide, Err(sentence) if sentence.contains("end 1 running terminal session(s)")),
            "got {hide:?}"
        );
        let close = check(handle, &desk.state, "local::w-shown", Gesture::Close);
        assert!(
            matches!(&close, Err(sentence) if sentence.contains("end 1 other running")),
            "got {close:?}"
        );
        // The hidden window is not shown, so a gesture on it takes nothing away.
        assert_eq!(
            check(handle, &desk.state, "local::w-hidden", Gesture::Close),
            Ok(())
        );

        // A second shown window keeps chan running.
        desk.window("lib-00ff::w-remote");
        assert_eq!(
            check(handle, &desk.state, "local::w-shown", Gesture::Hide),
            Ok(())
        );
    }

    /// `cs window hide` and the launcher's Hide flag the window and ask for its
    /// close, and the bury lands on a later turn of the event loop: a second
    /// hide in between must not take the first window for a shown one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_window_whose_hide_is_under_way_is_not_a_shown_window() {
        let desk = Desk::new().await;
        desk.window("local::w-a");
        desk.window("local::w-b");
        let url = desk
            .embedded()
            .open_terminal_with_command("true".into())
            .await
            .unwrap()
            .0;
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-a"))
            .await;
        desk.state.mark_silent_hide("local::w-a");
        let second = check(desk.app.handle(), &desk.state, "local::w-b", Gesture::Hide);
        assert!(second.is_err(), "the second hide went ahead: {second:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_close_does_not_count_the_sessions_its_own_window_ends() {
        let desk = Desk::new().await;
        desk.window("local::w-last");
        let handle = desk.app.handle();
        let url = desk
            .embedded()
            .open_terminal_with_command("true".into())
            .await
            .unwrap()
            .0;
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-last"))
            .await;
        assert_eq!(
            check(handle, &desk.state, "local::w-last", Gesture::Close),
            Ok(()),
            "the window's own shell ends by the close itself"
        );
        assert!(check(handle, &desk.state, "local::w-last", Gesture::Hide).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_control_terminal_hides_in_place_and_closes_with_its_own_script() {
        let desk = Desk::new().await;
        desk.window("control-terminal-ds");
        let url = desk.control_terminal("ds").await;
        desk.embedded().spawn_terminal_for_tests(&url, None).await;
        let handle = desk.app.handle();
        assert_eq!(
            check(handle, &desk.state, "control-terminal-ds", Gesture::Hide),
            Ok(()),
            "a control terminal hides in place, so chan keeps a window"
        );
        assert_eq!(
            check(handle, &desk.state, "control-terminal-ds", Gesture::Close),
            Ok(()),
            "the connect script ends with its own window"
        );
    }

    #[test]
    fn concurrent_close_reservations_on_last_two_shown_windows_serialize_under_gate() {
        let mut state = LastWindowState::new();
        let shown = vec!["local::w-a".to_string(), "local::w-b".to_string()];
        let buried = HashSet::new();

        // First close sees w-b still shown, so it passes and reserves w-a.
        let (first_reading, first_token) = state
            .check_and_reserve_close(&shown, &buried, "local::w-a", Gesture::Close, 2, 1)
            .expect("first close should pass with sibling shown");
        assert_eq!(first_reading, Some(reading(1, 2, 1)));
        assert!(state.pending_labels().contains("local::w-a"));

        // Second concurrent close sees w-a already reserved, so others_shown drops
        // to zero and the remaining live session refuses the close.
        let second =
            state.check_and_reserve_close(&shown, &buried, "local::w-b", Gesture::Close, 2, 1);
        assert!(
            matches!(&second, Err(sentence) if sentence.contains("last shown window")),
            "second close must see first reservation and refuse: {second:?}"
        );
        assert!(
            !state.pending_labels().contains("local::w-b"),
            "refused close must not leave a pending reservation"
        );

        // Even with zero live terminals, the second close observes others_shown == 0
        // so callers route it to last-window quit instead of a stale non-last close.
        let (second_zero_reading, second_zero_token) = state
            .check_and_reserve_close(&shown, &buried, "local::w-b", Gesture::Close, 0, 0)
            .expect("zero live terminals permits last-window close");
        assert_eq!(second_zero_reading, Some(reading(0, 0, 0)));

        // Releasing individual tokens frees only that reservation; clear_label
        // drops all reservations on Destroyed.
        state.release_reservation("local::w-b", second_zero_token);
        assert!(!state.pending_labels().contains("local::w-b"));
        assert!(state.pending_labels().contains("local::w-a"));
        state.release_reservation("local::w-a", first_token);
        assert!(state.pending_labels().is_empty());
    }

    #[test]
    fn uncommitted_close_reservation_rolls_back_and_committed_waits_for_clear_label() {
        let gate = Arc::new(Mutex::new(LastWindowState::new()));
        let shown = vec!["local::w-a".to_string(), "local::w-b".to_string()];
        let buried = HashSet::new();

        {
            let token = gate
                .lock()
                .unwrap()
                .check_and_reserve_close(&shown, &buried, "local::w-a", Gesture::Close, 1, 0)
                .expect("first reservation")
                .1;
            let _guard = CloseReservation::new(Arc::clone(&gate), "local::w-a", token);
            assert!(gate.lock().unwrap().pending_labels().contains("local::w-a"));
            // Guard drops uncommitted here, rolling back the reservation.
        }
        assert!(
            !gate.lock().unwrap().pending_labels().contains("local::w-a"),
            "dropping an uncommitted reservation must release the label"
        );

        // Overlapping tokens for the same label roll back independently.
        let tok_one = gate.lock().unwrap().reserve_closing("local::w-a");
        let tok_two = gate.lock().unwrap().reserve_closing("local::w-a");
        {
            let _first = CloseReservation::new(Arc::clone(&gate), "local::w-a", tok_one);
            let mut second = CloseReservation::new(Arc::clone(&gate), "local::w-a", tok_two);
            second.commit_awaiting_destroy();
        }
        assert!(
            gate.lock().unwrap().pending_labels().contains("local::w-a"),
            "committed reservation must survive guard drop until on_destroyed"
        );

        // Simulating serve::on_destroyed frees the label for future checks.
        gate.lock().unwrap().clear_label("local::w-a");
        assert!(gate.lock().unwrap().pending_labels().is_empty());
        assert!(gate
            .lock()
            .unwrap()
            .check_and_reserve_close(&shown, &buried, "local::w-b", Gesture::Close, 1, 0)
            .is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reserve_window_serializes_concurrent_closes_on_mock_desktop() {
        let desk = Desk::new().await;
        desk.window("local::w-a");
        desk.window("local::w-b");
        let url = desk
            .embedded()
            .open_terminal_with_command("true".into())
            .await
            .unwrap()
            .0;
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-a"))
            .await;
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-b"))
            .await;

        let gate = Arc::new(Mutex::new(LastWindowState::new()));
        let (first_reading, mut first_guard) = reserve_window(
            desk.app.handle(),
            &desk.state,
            &gate,
            "local::w-a",
            Gesture::Close,
        )
        .expect("first close passes while w-b is shown");
        assert_eq!(first_reading.map(|r| r.others_shown), Some(1));
        first_guard.commit_awaiting_destroy();
        drop(first_guard);

        let second = reserve_window(
            desk.app.handle(),
            &desk.state,
            &gate,
            "local::w-b",
            Gesture::Close,
        );
        assert!(
            second.is_err(),
            "second close must see w-a reserved and refuse while w-a's terminal still lives"
        );
        assert!(put_away_with_pending(&desk.state, &gate.lock().unwrap()).contains("local::w-a"));

        gate.lock().unwrap().clear_label("local::w-a");
        assert!(!gate.lock().unwrap().pending_labels().contains("local::w-a"));
    }

    #[test]
    fn reading_for_set_excluding_reservation_ignores_own_entries_and_sees_other_reservations() {
        let gate = Arc::new(Mutex::new(LastWindowState::new()));
        let shown = vec![
            "control-terminal-ds".to_string(),
            "lib-ds::w-1".to_string(),
            "local::w-other".to_string(),
        ];
        let buried = HashSet::new();
        let closing = vec!["control-terminal-ds".to_string(), "lib-ds::w-1".to_string()];

        let (initial, entries) = gate
            .lock()
            .unwrap()
            .check_and_reserve_close_set(&shown, &buried, &closing, Gesture::Close, 3, 1)
            .expect("initial set reservation");
        assert_eq!(initial, Some(reading(1, 3, 1)));
        let reservation = CloseSetReservation::new(Arc::clone(&gate), entries);

        // With own entries reserved, plain reading_for_set treats the closing
        // set as already gone, whereas excluding own entries reproduces the
        // live reading.
        {
            let guard = gate.lock().unwrap();
            assert_eq!(guard.reading_for_set(&shown, &buried, &closing, 3, 1), None);
            assert_eq!(
                guard.reading_for_set_excluding_reservation(
                    &shown,
                    &buried,
                    &closing,
                    reservation.entries(),
                    3,
                    1,
                ),
                Some(reading(1, 3, 1))
            );
        }

        // A concurrent reservation on the sibling shown window drops
        // others_shown to zero while own entries remain ignored.
        let sibling_token = gate.lock().unwrap().reserve_closing("local::w-other");
        {
            let guard = gate.lock().unwrap();
            assert_eq!(
                guard.reading_for_set_excluding_reservation(
                    &shown,
                    &buried,
                    &closing,
                    reservation.entries(),
                    3,
                    1,
                ),
                Some(reading(0, 3, 1))
            );
        }
        gate.lock()
            .unwrap()
            .release_reservation("local::w-other", sibling_token);

        // Burying the sibling shown window also drops others_shown to zero.
        let mut buried_sibling = HashSet::new();
        buried_sibling.insert("local::w-other".to_string());
        {
            let guard = gate.lock().unwrap();
            assert_eq!(
                guard.reading_for_set_excluding_reservation(
                    &shown,
                    &buried_sibling,
                    &closing,
                    reservation.entries(),
                    3,
                    1,
                ),
                Some(reading(0, 3, 1))
            );
        }

        // A competing reservation with a different token on the same closing
        // labels still excludes them.
        let competing_ctrl = gate.lock().unwrap().reserve_closing("control-terminal-ds");
        let competing_win = gate.lock().unwrap().reserve_closing("lib-ds::w-1");
        {
            let guard = gate.lock().unwrap();
            assert_eq!(
                guard.reading_for_set_excluding_reservation(
                    &shown,
                    &buried,
                    &closing,
                    reservation.entries(),
                    3,
                    1,
                ),
                None
            );
        }
        gate.lock()
            .unwrap()
            .release_reservation("control-terminal-ds", competing_ctrl);
        gate.lock()
            .unwrap()
            .release_reservation("lib-ds::w-1", competing_win);
        drop(reservation);
        assert!(gate.lock().unwrap().pending_labels().is_empty());
    }
}
