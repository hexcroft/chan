//! Native startup warnings for GUI launches before a Tauri app exists.

use std::io::IsTerminal;

/// Show a native warning before Tauri starts. Launchers usually discard
/// stderr. A modal would block terminal, SSH and CI callers until dismissed.
pub(crate) fn show(title: &str, text: &str) {
    let unattended = ["CI", "SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|key| std::env::var_os(key).is_some());
    tell_user(std::io::stderr().is_terminal(), unattended, || {
        show_message(title, text)
    });
}

fn tell_user(stderr_is_terminal: bool, unattended: bool, show: impl FnOnce()) {
    if !stderr_is_terminal && !unattended {
        show();
    }
}

/// Use rfd directly because the Tauri dialog plugin requires an app handle.
#[cfg(any(target_os = "macos", windows))]
fn show_message(title: &str, text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title(title)
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// A blocking rfd dialog waits forever if its GTK thread cannot open a
/// display. Initializing GTK here lets a headless launch exit with the
/// logged error alone. The process exits when the dialog is dismissed.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn show_message(title: &str, text: &str) {
    if let Err(error) = gtk::init() {
        tracing::warn!(%error, "no display to show the message on");
        return;
    }
    crate::native_dialog::show_warning_blocking(title, text);
}

#[cfg(not(any(
    target_os = "macos",
    windows,
    target_os = "linux",
    target_os = "freebsd"
)))]
fn show_message(_: &str, _: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_notice_only_shows_for_a_local_launch_without_a_terminal() {
        for (terminal, unattended, expected) in [
            (true, false, false),
            (true, true, false),
            (false, true, false),
            (false, false, true),
        ] {
            let mut shown = false;
            tell_user(terminal, unattended, || shown = true);
            assert_eq!(
                shown, expected,
                "terminal={terminal} unattended={unattended}"
            );
        }
    }
}
