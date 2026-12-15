//! The mobile app's pace for the pings each devserver's window feed sends:
//! the [`ProbePacer`] that turns the app's foreground into the shared
//! [`ProbePace`]. The reading those pings feed is
//! [`chan_server::connection_reading`], driven by the feed's pump
//! (`window_feed`).

use chan_server::connection_reading::ProbePace;
use tokio::sync::watch;

/// The mobile app's [`ProbePace`], shared by every connected devserver feed.
/// Starts focused because the single-webview mobile app boots in the foreground;
/// background/foreground transitions flip focus and returning to Computers
/// nudges a fresh ping.
pub(crate) struct ProbePacer {
    pace: watch::Sender<ProbePace>,
}

impl Default for ProbePacer {
    fn default() -> Self {
        Self {
            pace: watch::channel(ProbePace {
                focused: true,
                nudges: 0,
            })
            .0,
        }
    }
}

impl ProbePacer {
    pub(crate) fn subscribe(&self) -> watch::Receiver<ProbePace> {
        self.pace.subscribe()
    }

    pub(crate) fn set_focused(&self, focused: bool) {
        self.pace.send_if_modified(|pace| pace.take_focus(focused));
    }

    pub(crate) fn ping_now(&self) {
        self.pace
            .send_modify(|pace| pace.nudges = pace.nudges.wrapping_add(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_starts_focused_and_nudges_on_foreground_and_ping_now() {
        let pacer = ProbePacer::default();
        let pace = pacer.subscribe();
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: true,
                nudges: 0
            }
        );
        pacer.set_focused(true);
        assert_eq!(pace.borrow().nudges, 0, "staying focused sends no nudge");
        pacer.set_focused(false);
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: false,
                nudges: 0
            }
        );
        pacer.set_focused(true);
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: true,
                nudges: 1
            }
        );
        pacer.ping_now();
        assert_eq!(pace.borrow().nudges, 2);
    }
}
