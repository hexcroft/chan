//! The desktop's pace for the pings each devserver's window feed sends: the
//! [`ProbePacer`] that turns the focus of the desktop's windows into the
//! shared [`ProbePace`]. The reading those pings feed is
//! [`chan_server::connection_reading`], driven by the feed's pump
//! (`window_watcher_wiring`).

use std::collections::HashSet;
use std::sync::Mutex;

use chan_server::connection_reading::ProbePace;
use tokio::sync::watch;

/// What holds the keyboard in a window of the desktop: the window's own
/// webview, or the Computers screen, a webview of its own over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FocusHolder {
    Window,
    Screen,
}

/// The desktop's [`ProbePace`], shared by every feed's pump.
pub(crate) struct ProbePacer {
    /// What has the focus in the desktop's windows, by window label. A move
    /// of the focus between two windows, or between a window's webview and
    /// its Computers screen, can report the loss first.
    focused: Mutex<HashSet<(String, FocusHolder)>>,
    pace: watch::Sender<ProbePace>,
}

impl Default for ProbePacer {
    fn default() -> Self {
        Self {
            focused: Mutex::default(),
            pace: watch::channel(ProbePace::default()).0,
        }
    }
}

impl ProbePacer {
    pub(crate) fn subscribe(&self) -> watch::Receiver<ProbePace> {
        self.pace.subscribe()
    }

    /// A window of the desktop gained or lost the focus, or went away
    /// (`focused` false). When the desktop gains the focus, every feed
    /// pings once, in the same update of the pace. A move of the focus
    /// between two windows pings once too when it is reported loss first,
    /// as the desktop losing the focus and gaining it, and not when it is
    /// reported gain first.
    pub(crate) fn window_focus(&self, label: &str, focused: bool) {
        self.holder_focus(label, FocusHolder::Window, focused);
    }

    /// The Computers screen over window `host` gained or lost the keyboard,
    /// or was hidden or dropped (`focused` false). The window has the focus
    /// while either its own webview or its screen holds it. Only Windows
    /// reports a screen's focus: there tauri-runtime-wry synthesizes a
    /// window's focus from its own webview's WebView2 controller, so the
    /// screen taking the keyboard reads as the window losing the focus, and
    /// no gain follows while the screen holds it. Elsewhere a window's focus
    /// is the native window's, which the screen's webview leaves alone.
    pub(crate) fn screen_focus(&self, host: &str, focused: bool) {
        self.holder_focus(host, FocusHolder::Screen, focused);
    }

    fn holder_focus(&self, label: &str, holder: FocusHolder, focused: bool) {
        let now_focused = {
            let mut holders = self.focused.lock().unwrap_or_else(|e| e.into_inner());
            let key = (label.to_string(), holder);
            if focused {
                holders.insert(key);
            } else {
                holders.remove(&key);
            }
            !holders.is_empty()
        };
        self.pace
            .send_if_modified(|pace| pace.take_focus(now_focused));
    }

    /// Ask every feed whose devserver has answered for one ping now.
    pub(crate) fn ping_now(&self) {
        self.pace
            .send_modify(|pace| pace.nudges = pace.nudges.wrapping_add(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_gaining_the_focus_asks_for_one_ping() {
        let pacer = ProbePacer::default();
        let pace = pacer.subscribe();
        assert_eq!(*pace.borrow(), ProbePace::default());
        pacer.window_focus("a", true);
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: true,
                nudges: 1
            }
        );
        // The focus moving to another window, gain first: no new ping.
        pacer.window_focus("b", true);
        pacer.window_focus("a", false);
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: true,
                nudges: 1
            }
        );
        // Loss first, the move is the desktop losing the focus and gaining
        // it again: one ping.
        pacer.window_focus("b", false);
        assert!(!pace.borrow().focused);
        pacer.window_focus("c", true);
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: true,
                nudges: 2
            }
        );
        // The last focused window going away is the desktop losing it.
        pacer.window_focus("c", false);
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: false,
                nudges: 2
            }
        );
        pacer.window_focus("d", true);
        assert_eq!(pace.borrow().nudges, 3);
        pacer.ping_now();
        assert_eq!(pace.borrow().nudges, 4);
    }

    /// The reports Windows makes while a window's Computers screen holds the
    /// keyboard: the window's own webview loses the focus to the screen, and
    /// the screen's webview reports its gain and its loss.
    #[test]
    fn a_window_whose_computers_screen_holds_the_keyboard_keeps_the_focus() {
        let focused = |nudges| ProbePace {
            focused: true,
            nudges,
        };
        let pacer = ProbePacer::default();
        let pace = pacer.subscribe();
        pacer.window_focus("w", true);
        assert_eq!(*pace.borrow(), focused(1));
        // The screen shows and takes the keyboard, its gain reported first.
        pacer.screen_focus("w", true);
        pacer.window_focus("w", false);
        assert_eq!(
            *pace.borrow(),
            focused(1),
            "the screen taking the keyboard read as the window losing it"
        );
        // The user goes to another application.
        pacer.screen_focus("w", false);
        assert!(!pace.borrow().focused, "a screen's loss kept the focus");
        // The user comes back: the window's webview gains the focus, and the
        // screen takes the keyboard back from it.
        pacer.window_focus("w", true);
        pacer.screen_focus("w", true);
        pacer.window_focus("w", false);
        assert_eq!(*pace.borrow(), focused(2));
        // The screen hides and hands the keyboard to the window's webview.
        pacer.screen_focus("w", false);
        pacer.window_focus("w", true);
        assert!(pace.borrow().focused);
        // The window's loss, reported before its screen's gain.
        pacer.window_focus("w", false);
        pacer.screen_focus("w", true);
        assert!(pace.borrow().focused);
        // Another window's focus is no screen's: the screen of "w" keeps
        // the desktop focused after "v" loses it.
        pacer.window_focus("v", true);
        pacer.window_focus("v", false);
        assert!(pace.borrow().focused);
        pacer.screen_focus("w", false);
        assert!(!pace.borrow().focused);
    }
}
