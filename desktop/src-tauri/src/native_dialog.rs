//! Confirm dialogs that honor Return-to-default on macOS and GTK.
//!
//! A confirm routed through `tauri_plugin_dialog` (rfd under the hood)
//! gets the button ORDER right, but on macOS rfd's async alert
//! window never becomes *key*, so a Return keypress is never routed to the
//! default button -- the user must click. There is no plugin-level setter to
//! fix it (traced to tauri-plugin-dialog 2.7.1 -> rfd 0.16.0).
//!
//! On macOS we therefore build an `NSAlert` directly, give its default
//! (first/blue) button the Return key-equivalent, give the secondary button
//! Escape, bring the app forward, and run it MODALLY. `runModal` makes the
//! alert's window key and main and spins its own nested event loop, so Return
//! reaches the default button and -- unlike rfd's *blocking* show, which would
//! wedge the outer event loop -- it cannot deadlock the main thread (it pumps
//! itself).
//!
//! On GTK, rfd's async message dialog spawns its own GTK loop thread, makes
//! message labels selectable (taking initial focus), sets no default response,
//! and leaves `GtkMessageDialog`'s ATK accessible name as the generic level
//! string `"Information"`. `close_window` therefore builds a `gtk::MessageDialog`
//! directly on Tauri's main thread, sets its window title and ATK accessible
//! name, sets `Keep Window` as the focused Return default, and handles both
//! responses and widget destruction without blocking the outer loop.
//!
//! On Win32 (and for `confirm` on GTK) the plugin dialog handles the prompt
//! and its result is dispatched back to the main thread. Callers stay
//! platform-agnostic.
//!
//! `confirm` is callback-shaped: the result callback runs on the main thread.
//! On macOS modals dispatch via GCD's main queue so they fire on a fresh
//! main-loop turn outside tao's callback lock, keeping close and termination
//! handlers non-blocking and deadlock-free.

use tauri::AppHandle;

#[cfg(target_os = "macos")]
use objc2::MainThreadMarker;

const CLOSE_WINDOW_TITLE: &str = "Close this window and quit chan?";
const CLOSE_WINDOW_KEEP: &str = "Keep Window";
const CLOSE_WINDOW_QUIT: &str = "Close and Quit";
const CLOSE_WINDOW_CANCEL: &str = "Cancel";

/// Show a two-button confirm. `on_result(true)` runs when the user chose the
/// default (first/blue) button; `on_result(false)` for the secondary button
/// or Escape. The callback runs on the main thread.
pub(crate) fn confirm(
    app: &AppHandle,
    title: &str,
    message: &str,
    default_label: &str,
    secondary_label: &str,
    on_result: impl FnOnce(bool) + Send + 'static,
) {
    #[cfg(target_os = "macos")]
    {
        let _ = app;
        let title = title.to_owned();
        let message = message.to_owned();
        let default_label = default_label.to_owned();
        let secondary_label = secondary_label.to_owned();
        crate::macos_terminate::macos_dispatch_main_async(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                tracing::warn!("native confirm dialog did not run on the main thread");
                on_result(false);
                return;
            };
            let chose_default = run_native_alert(
                mtm,
                &title,
                &message,
                &default_label,
                Some(&secondary_label),
            );
            on_result(chose_default);
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
        app.dialog()
            .message(message)
            .title(title)
            .buttons(MessageDialogButtons::OkCancelCustom(
                default_label.to_owned(),
                secondary_label.to_owned(),
            ))
            .show({
                let app = app.clone();
                move |answer| dispatch_result(&app, answer, on_result)
            });
    }
}

/// Last-window question for a surface with no SPA. Keep is the Return
/// default; Escape and dismiss also keep. The separate Cancel button gives
/// both platform dialog APIs an explicit safe Escape result.
pub(crate) fn close_window(
    app: &AppHandle,
    message: &str,
    on_result: impl FnOnce(bool) + Send + 'static,
) {
    #[cfg(target_os = "macos")]
    {
        let _ = app;
        let message = message.to_owned();
        crate::macos_terminate::macos_dispatch_main_async(move || {
            use objc2_app_kit::{NSAlert, NSAlertSecondButtonReturn, NSApplication};
            use objc2_foundation::NSString;
            let Some(mtm) = MainThreadMarker::new() else {
                tracing::warn!("native close question did not run on the main thread");
                on_result(false);
                return;
            };
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str(CLOSE_WINDOW_TITLE));
            alert.setInformativeText(&NSString::from_str(&message));
            alert
                .addButtonWithTitle(&NSString::from_str(CLOSE_WINDOW_KEEP))
                .setKeyEquivalent(&NSString::from_str("\r"));
            alert
                .addButtonWithTitle(&NSString::from_str(CLOSE_WINDOW_QUIT))
                .setKeyEquivalent(&NSString::from_str(""));
            alert
                .addButtonWithTitle(&NSString::from_str(CLOSE_WINDOW_CANCEL))
                .setKeyEquivalent(&NSString::from_str("\u{1b}"));
            #[allow(deprecated)]
            NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
            on_result(alert.runModal() == NSAlertSecondButtonReturn);
        });
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gtk::prelude::*;

        let app_result = app.clone();
        let message = message.to_owned();
        let scheduled = app.run_on_main_thread(move || {
            let dialog = gtk::MessageDialog::new(
                None::<&gtk::Window>,
                gtk::DialogFlags::MODAL,
                gtk::MessageType::Info,
                gtk::ButtonsType::None,
                CLOSE_WINDOW_TITLE,
            );
            dialog.set_title(CLOSE_WINDOW_TITLE);
            dialog.set_secondary_text(Some(&message));
            if let Some(accessible) = dialog.accessible() {
                // GtkMessageDialog initializes its ATK accessible name to the
                // stock level string ("Information"), which shadows the window
                // title on AT-SPI unless overwritten here.
                accessible.set_name(CLOSE_WINDOW_TITLE);
            }
            let keep = dialog.add_button(CLOSE_WINDOW_KEEP, gtk::ResponseType::Yes);
            dialog.add_button(CLOSE_WINDOW_QUIT, gtk::ResponseType::No);
            dialog.add_button(CLOSE_WINDOW_CANCEL, gtk::ResponseType::Cancel);
            dialog.set_default_response(gtk::ResponseType::Yes);
            dialog.set_position(gtk::WindowPosition::Center);

            let callback = Rc::new(RefCell::new(Some(on_result)));

            let app_for_response = app_result.clone();
            let cb_for_response = Rc::clone(&callback);
            dialog.connect_response(move |dialog, response| {
                if let Some((outcome, cb)) = take_gtk_close_response(&cb_for_response, response) {
                    if outcome.destroy_dialog {
                        // SAFETY: GTK's documented async dialog pattern; signal
                        // emission holds a ref to `dialog`, `callback` has
                        // already been drained with its `RefMut` dropped so
                        // `connect_destroy` is a no-op, and `dialog` is not
                        // accessed again after destruction.
                        unsafe {
                            dialog.destroy();
                        }
                    }
                    dispatch_result(&app_for_response, outcome.close, cb);
                }
            });

            let app_for_destroy = app_result;
            let cb_for_destroy = callback;
            dialog.connect_destroy(move |_| {
                if let Some(cb) = take_gtk_close_destroy(&cb_for_destroy) {
                    dispatch_result(&app_for_destroy, false, cb);
                }
            });

            dialog.show_all();
            keep.grab_focus();
            dialog.present();
        });
        if let Err(error) = scheduled {
            tracing::warn!(%error, "scheduling native close question failed");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "freebsd")))]
    {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogResult};
        app.dialog()
            .message(message)
            .title(CLOSE_WINDOW_TITLE)
            .buttons(MessageDialogButtons::YesNoCancelCustom(
                CLOSE_WINDOW_KEEP.into(),
                CLOSE_WINDOW_QUIT.into(),
                CLOSE_WINDOW_CANCEL.into(),
            ))
            .show_with_result({
                let app = app.clone();
                move |answer| {
                    dispatch_result(
                        &app,
                        matches!(
                            answer,
                            MessageDialogResult::Custom(ref label) if label == CLOSE_WINDOW_QUIT
                        ),
                        on_result,
                    );
                }
            });
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GtkCloseOutcome {
    close: bool,
    destroy_dialog: bool,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn take_gtk_close_response<F>(
    pending: &std::cell::RefCell<Option<F>>,
    response: gtk::ResponseType,
) -> Option<(GtkCloseOutcome, F)> {
    let cb = pending.borrow_mut().take()?;
    Some((
        GtkCloseOutcome {
            close: response == gtk::ResponseType::No,
            destroy_dialog: response != gtk::ResponseType::DeleteEvent,
        },
        cb,
    ))
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn take_gtk_close_destroy<F>(pending: &std::cell::RefCell<Option<F>>) -> Option<F> {
    pending.borrow_mut().take()
}

/// Plugin dialogs complete on a worker thread and GTK dialog handlers run
/// inside GTK signal emission; dispatch the result onto a fresh main-loop turn
/// so callers safely read or mutate native webviews after dialog teardown.
#[cfg(not(target_os = "macos"))]
fn dispatch_result(app: &AppHandle, answer: bool, on_result: impl FnOnce(bool) + Send + 'static) {
    if let Err(error) = app.run_on_main_thread(move || on_result(answer)) {
        tracing::warn!(%error, "scheduling native dialog result failed");
    }
}

/// Build and run a native `NSAlert` modally on the main thread. Returns true
/// when the user chose the default (first) button. `secondary_label` is
/// `None` for a single-OK notice.
///
/// Must be called on the main thread (`NSAlert` is main-thread-only); the
/// `MainThreadMarker` proves it.
#[cfg(target_os = "macos")]
fn run_native_alert(
    mtm: MainThreadMarker,
    title: &str,
    message: &str,
    default_label: &str,
    secondary_label: Option<&str>,
) -> bool {
    use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication};
    use objc2_foundation::NSString;

    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    alert.setAlertStyle(NSAlertStyle::Informational);

    // First button added is the default: rightmost, blue. AppKit already keys
    // it to Return, but we set it explicitly so the routing never depends on
    // that implicit default. `runModal` below makes the alert window key so Return
    // actually reaches this button.
    let default_btn = alert.addButtonWithTitle(&NSString::from_str(default_label));
    default_btn.setKeyEquivalent(&NSString::from_str("\r"));
    if let Some(secondary) = secondary_label {
        let secondary_btn = alert.addButtonWithTitle(&NSString::from_str(secondary));
        // Escape dismisses to the secondary (the safe "Keep open" / "Cancel" /
        // "Later" choice), preserving the previous Escape behaviour.
        secondary_btn.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    }

    // The prompt can fire while chan is not frontmost (notably the on-launch
    // update-ready prompt). Bring the app forward so the modal alert becomes
    // key and Return routes. `activateIgnoringOtherApps` is deprecated on
    // macOS 14 but is the only variant available below it; `#[allow(deprecated)]`
    // mirrors the deprecated-but-still-correct AppKit calls in `dropped_paths.rs`.
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);

    // Synchronous, self-pumping nested modal loop -- safe on the main thread
    // (it does not depend on the outer event loop, so no deadlock).
    let response = alert.runModal();
    response == NSAlertFirstButtonReturn
}

const UNCONFIRMED_KEEP_EDITING: &str = "Keep editing";
const UNCONFIRMED_KEEP_ON_DEVICE: &str = "Keep on this device and close";
const UNCONFIRMED_CLOSE_WITHOUT_EDITS: &str = "Close without these edits";

#[cfg(any(target_os = "macos", test))]
const SIGNIFICANT_MODIFIER_MASK: usize = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20);
#[cfg(any(target_os = "macos", test))]
const COMMAND_MODIFIER_FLAG: usize = 1 << 20;

/// User choice from the native unconfirmed-edits prompt. Any dismissal, Escape,
/// or platform failure maps to [`KeepEditing`](Self::KeepEditing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnconfirmedCloseChoice {
    KeepEditing,
    KeepOnDeviceAndClose,
    CloseWithoutEdits,
}

/// Whether a macOS key equivalent cancels a modal alert back to the safe
/// default button: Escape (`key_code == 53` or `"\u{1b}"`) or `Cmd+.`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn is_alert_cancel_key_equivalent(
    chars: &str,
    key_code: u16,
    command_modifier: bool,
) -> bool {
    key_code == 53 || chars == "\u{1b}" || (command_modifier && chars == ".")
}

/// Filter `NSEvent` modifier flags down to `Shift | Control | Option | Command`
/// so lock/function/numpad bits do not defeat Escape or `Cmd+.` while extra
/// modifiers (`Shift+Escape`, `Option+Cmd+.`) are rejected.
#[cfg(any(target_os = "macos", test))]
fn is_alert_cancel_key_event(key_code: u16, chars: Option<&str>, modifier_flags: usize) -> bool {
    let mods = modifier_flags & SIGNIFICANT_MODIFIER_MASK;
    let chars_str = chars.unwrap_or("");
    if mods == 0 {
        is_alert_cancel_key_equivalent(chars_str, key_code, false)
    } else if mods == COMMAND_MODIFIER_FLAG {
        chars_str == "." && is_alert_cancel_key_equivalent(chars_str, key_code, true)
    } else {
        false
    }
}

#[cfg_attr(
    not(any(
        target_os = "macos",
        windows,
        target_os = "linux",
        target_os = "freebsd"
    )),
    allow(dead_code)
)]
fn resolve_discard_label(confirm_label: &str) -> &str {
    if confirm_label.trim().is_empty() {
        UNCONFIRMED_CLOSE_WITHOUT_EDITS
    } else {
        confirm_label
    }
}

#[cfg(any(target_os = "macos", test))]
fn map_macos_alert_response(
    response: isize,
    button_map: &[(isize, UnconfirmedCloseChoice)],
) -> UnconfirmedCloseChoice {
    button_map
        .iter()
        .find_map(|(code, choice)| (*code == response).then_some(*choice))
        .unwrap_or(UnconfirmedCloseChoice::KeepEditing)
}

#[cfg(any(windows, test))]
fn map_custom_button_choice(
    clicked_label: Option<&str>,
    can_keep_on_device: bool,
    discard_label: &str,
) -> UnconfirmedCloseChoice {
    match clicked_label {
        Some(label) if label == UNCONFIRMED_KEEP_EDITING => UnconfirmedCloseChoice::KeepEditing,
        Some(label) if can_keep_on_device && label == UNCONFIRMED_KEEP_ON_DEVICE => {
            UnconfirmedCloseChoice::KeepOnDeviceAndClose
        }
        Some(label) if label == discard_label => UnconfirmedCloseChoice::CloseWithoutEdits,
        _ => UnconfirmedCloseChoice::KeepEditing,
    }
}

/// Show the native unconfirmed-edits prompt synchronously and return the user's
/// choice. Always fails closed to [`UnconfirmedCloseChoice::KeepEditing`] on
/// Escape, window dismissal, or platform dispatch error.
///
/// Offers `"Keep editing"` (default / Return / Escape), `"Keep on this device
/// and close"` only when `can_keep_on_device` is true, and `confirm_label`
/// (falling back to `"Close without these edits"` when blank).
pub(crate) fn quit_unconfirmed_edits(
    parent: Option<&tauri::WebviewWindow>,
    title: &str,
    message: &str,
    can_keep_on_device: bool,
    confirm_label: &str,
) -> UnconfirmedCloseChoice {
    #[cfg(target_os = "macos")]
    {
        let _ = parent;
        let discard_label = resolve_discard_label(confirm_label);
        if let Some(mtm) = MainThreadMarker::new() {
            return run_unconfirmed_alert(mtm, title, message, can_keep_on_device, discard_label);
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let title = title.to_owned();
        let message = message.to_owned();
        let discard_label = discard_label.to_owned();
        crate::macos_terminate::macos_dispatch_main_async(move || {
            let choice = MainThreadMarker::new()
                .map(|mtm| {
                    run_unconfirmed_alert(mtm, &title, &message, can_keep_on_device, &discard_label)
                })
                .unwrap_or(UnconfirmedCloseChoice::KeepEditing);
            let _ = tx.send(choice);
        });
        rx.recv().unwrap_or(UnconfirmedCloseChoice::KeepEditing)
    }
    #[cfg(windows)]
    {
        let discard_label = resolve_discard_label(confirm_label);
        let buttons = if can_keep_on_device {
            rfd::MessageButtons::YesNoCancelCustom(
                UNCONFIRMED_KEEP_EDITING.to_owned(),
                UNCONFIRMED_KEEP_ON_DEVICE.to_owned(),
                discard_label.to_owned(),
            )
        } else {
            rfd::MessageButtons::OkCancelCustom(
                UNCONFIRMED_KEEP_EDITING.to_owned(),
                discard_label.to_owned(),
            )
        };
        let mut dialog = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title(title)
            .set_description(message)
            .set_buttons(buttons);
        if let Some(parent) = parent {
            dialog = dialog.set_parent(parent);
        }
        let result = dialog.show();
        let clicked = match &result {
            rfd::MessageDialogResult::Custom(label) => Some(label.as_str()),
            _ => None,
        };
        map_custom_button_choice(clicked, can_keep_on_device, discard_label)
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gtk::prelude::*;

        if !gtk::is_initialized() {
            return UnconfirmedCloseChoice::KeepEditing;
        }
        let discard_label = resolve_discard_label(confirm_label);
        if gtk::is_initialized_main_thread() {
            let parent_gtk = parent.and_then(|window| window.gtk_window().ok());
            let (dialog, keep) = build_gtk_unconfirmed_dialog(
                parent_gtk
                    .as_ref()
                    .map(|window| window.upcast_ref::<gtk::Window>()),
                title,
                message,
                can_keep_on_device,
                discard_label,
            );
            dialog.show_all();
            keep.grab_focus();
            dialog.present();
            let outcome = map_gtk_unconfirmed_response(dialog.run(), can_keep_on_device);
            if outcome.destroy_dialog {
                // SAFETY: `dialog.run()` has returned and `dialog` is not
                // accessed again after destruction.
                unsafe {
                    dialog.destroy();
                }
            }
            return outcome.choice;
        }

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let parent_window = parent.cloned();
        let dispatch_window = parent_window.clone();
        let title = title.to_owned();
        let message = message.to_owned();
        let discard_label = discard_label.to_owned();
        let show_on_main = move || {
            let parent_gtk = parent_window
                .as_ref()
                .and_then(|window| window.gtk_window().ok());
            let (dialog, keep) = build_gtk_unconfirmed_dialog(
                parent_gtk
                    .as_ref()
                    .map(|window| window.upcast_ref::<gtk::Window>()),
                &title,
                &message,
                can_keep_on_device,
                &discard_label,
            );
            let pending = Rc::new(RefCell::new(Some(tx)));

            let pending_for_response = Rc::clone(&pending);
            dialog.connect_response(move |dialog, response| {
                if let Some((outcome, tx)) = take_gtk_unconfirmed_response(
                    &pending_for_response,
                    response,
                    can_keep_on_device,
                ) {
                    if outcome.destroy_dialog {
                        // SAFETY: GTK's async dialog pattern; `pending` is
                        // already drained with its `RefMut` dropped so
                        // `connect_destroy` is a no-op and `dialog` is not
                        // accessed again after destruction.
                        unsafe {
                            dialog.destroy();
                        }
                    }
                    let _ = tx.send(outcome.choice);
                }
            });

            let pending_for_destroy = pending;
            dialog.connect_destroy(move |_| {
                if let Some(tx) = take_gtk_unconfirmed_destroy(&pending_for_destroy) {
                    let _ = tx.send(UnconfirmedCloseChoice::KeepEditing);
                }
            });

            dialog.show_all();
            keep.grab_focus();
            dialog.present();
        };

        if let Some(window) = dispatch_window {
            if let Err(error) = window.run_on_main_thread(show_on_main) {
                tracing::warn!(%error, "scheduling native unconfirmed-edits dialog failed");
                return UnconfirmedCloseChoice::KeepEditing;
            }
        } else {
            gtk::glib::MainContext::default().invoke(show_on_main);
        }
        rx.recv().unwrap_or(UnconfirmedCloseChoice::KeepEditing)
    }
    #[cfg(not(any(
        target_os = "macos",
        windows,
        target_os = "linux",
        target_os = "freebsd"
    )))]
    {
        let _ = (parent, title, message, can_keep_on_device, confirm_label);
        UnconfirmedCloseChoice::KeepEditing
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GtkUnconfirmedOutcome {
    choice: UnconfirmedCloseChoice,
    destroy_dialog: bool,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn map_gtk_unconfirmed_response(
    response: gtk::ResponseType,
    can_keep_on_device: bool,
) -> GtkUnconfirmedOutcome {
    let choice = match response {
        gtk::ResponseType::Other(1) if can_keep_on_device => {
            UnconfirmedCloseChoice::KeepOnDeviceAndClose
        }
        gtk::ResponseType::Reject => UnconfirmedCloseChoice::CloseWithoutEdits,
        _ => UnconfirmedCloseChoice::KeepEditing,
    };
    GtkUnconfirmedOutcome {
        choice,
        destroy_dialog: response != gtk::ResponseType::DeleteEvent,
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn take_gtk_unconfirmed_response<F>(
    pending: &std::cell::RefCell<Option<F>>,
    response: gtk::ResponseType,
    can_keep_on_device: bool,
) -> Option<(GtkUnconfirmedOutcome, F)> {
    let cb = pending.borrow_mut().take()?;
    Some((
        map_gtk_unconfirmed_response(response, can_keep_on_device),
        cb,
    ))
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn take_gtk_unconfirmed_destroy<F>(pending: &std::cell::RefCell<Option<F>>) -> Option<F> {
    pending.borrow_mut().take()
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn build_gtk_unconfirmed_dialog(
    parent: Option<&gtk::Window>,
    title: &str,
    message: &str,
    can_keep_on_device: bool,
    discard_label: &str,
) -> (gtk::MessageDialog, gtk::Widget) {
    use gtk::prelude::*;

    let dialog = gtk::MessageDialog::new(
        parent,
        gtk::DialogFlags::MODAL,
        gtk::MessageType::Warning,
        gtk::ButtonsType::None,
        title,
    );
    dialog.set_title(title);
    dialog.set_secondary_text(Some(message));
    if let Some(accessible) = dialog.accessible() {
        // Override GtkMessageDialog's stock level name ("Warning") so AT-SPI
        // reports the actual dialog title.
        accessible.set_name(title);
    }
    let keep = dialog.add_button(UNCONFIRMED_KEEP_EDITING, gtk::ResponseType::Yes);
    if can_keep_on_device {
        dialog.add_button(UNCONFIRMED_KEEP_ON_DEVICE, gtk::ResponseType::Other(1));
    }
    dialog.add_button(discard_label, gtk::ResponseType::Reject);
    dialog.set_default_response(gtk::ResponseType::Yes);
    dialog.set_position(gtk::WindowPosition::Center);
    (dialog, keep)
}

#[cfg(target_os = "macos")]
mod macos_cancel_key {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
    use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{NSAlertFirstButtonReturn, NSApplication, NSResponder, NSView};
    use objc2_foundation::NSString;

    use super::is_alert_cancel_key_event;

    define_class!(
        // SAFETY: NSView subclassing requires main-thread-only access
        // (enforced via MainThreadOnly); this view holds no ivars and
        // implements no Drop.
        #[unsafe(super(NSView, NSResponder, NSObject))]
        #[thread_kind = MainThreadOnly]
        pub(super) struct AlertCancelKeyView;

        unsafe impl NSObjectProtocol for AlertCancelKeyView {}

        impl AlertCancelKeyView {
            /// Intercept Escape and Cmd+. on the alert window so cancelling a
            /// 2- or 3-button alert always returns the safe first button
            /// instead of triggering a destructive button.
            #[unsafe(method(performKeyEquivalent:))]
            fn perform_key_equivalent(&self, event: *mut AnyObject) -> bool {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if !event.is_null() {
                        // SAFETY: AppKit supplies a live NSEvent pointer to
                        // performKeyEquivalent:; these selectors are standard
                        // read-only NSEvent properties.
                        let (key_code, flags, chars): (u16, usize, Option<Retained<NSString>>) =
                            unsafe {
                                let event_ref = &*event;
                                let key_code: u16 = msg_send![event_ref, keyCode];
                                let flags: usize = msg_send![event_ref, modifierFlags];
                                let chars: Option<Retained<NSString>> =
                                    msg_send![event_ref, charactersIgnoringModifiers];
                                (key_code, flags, chars)
                            };
                        let chars_string = chars.as_ref().map(|s| s.to_string());
                        if is_alert_cancel_key_event(key_code, chars_string.as_deref(), flags) {
                            if let Some(mtm) = MainThreadMarker::new() {
                                NSApplication::sharedApplication(mtm)
                                    .stopModalWithCode(NSAlertFirstButtonReturn);
                            }
                            return true;
                        }
                    }
                    // SAFETY: NSView implements performKeyEquivalent: with the
                    // same NSEvent pointer argument and BOOL return value.
                    unsafe { msg_send![super(self), performKeyEquivalent: event] }
                }))
                .unwrap_or(false)
            }
        }
    );

    impl AlertCancelKeyView {
        pub(super) fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(());
            // SAFETY: NSView inherits `init` from NSResponder/NSObject,
            // creating a zero-sized view without adding NSGeometry features.
            unsafe { msg_send![super(this), init] }
        }
    }
}

#[cfg(target_os = "macos")]
fn run_unconfirmed_alert(
    mtm: MainThreadMarker,
    title: &str,
    message: &str,
    can_keep_on_device: bool,
    discard_label: &str,
) -> UnconfirmedCloseChoice {
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSAlertStyle,
        NSAlertThirdButtonReturn, NSApplication, NSView,
    };
    use objc2_foundation::NSString;

    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    alert.setAlertStyle(NSAlertStyle::Warning);

    let mut button_map = Vec::with_capacity(3);
    let keep_btn = alert.addButtonWithTitle(&NSString::from_str(UNCONFIRMED_KEEP_EDITING));
    keep_btn.setKeyEquivalent(&NSString::from_str("\r"));
    button_map.push((
        NSAlertFirstButtonReturn,
        UnconfirmedCloseChoice::KeepEditing,
    ));

    if can_keep_on_device {
        let keep_device_btn =
            alert.addButtonWithTitle(&NSString::from_str(UNCONFIRMED_KEEP_ON_DEVICE));
        keep_device_btn.setKeyEquivalent(&NSString::from_str(""));
        button_map.push((
            NSAlertSecondButtonReturn,
            UnconfirmedCloseChoice::KeepOnDeviceAndClose,
        ));

        let discard_btn = alert.addButtonWithTitle(&NSString::from_str(discard_label));
        discard_btn.setKeyEquivalent(&NSString::from_str(""));
        discard_btn.setHasDestructiveAction(true);
        button_map.push((
            NSAlertThirdButtonReturn,
            UnconfirmedCloseChoice::CloseWithoutEdits,
        ));
    } else {
        let discard_btn = alert.addButtonWithTitle(&NSString::from_str(discard_label));
        discard_btn.setKeyEquivalent(&NSString::from_str(""));
        discard_btn.setHasDestructiveAction(true);
        button_map.push((
            NSAlertSecondButtonReturn,
            UnconfirmedCloseChoice::CloseWithoutEdits,
        ));
    }

    // Lay out the alert before attaching the zero-sized cancel-key view so the
    // alert's window and content view exist without adding extra vertical space.
    alert.layout();
    let cancel_view = macos_cancel_key::AlertCancelKeyView::new(mtm);
    if let Some(content_view) = alert.window().contentView() {
        let subview: &NSView = &cancel_view;
        content_view.addSubview(subview);
    }

    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);

    let response = alert.runModal();
    map_macos_alert_response(response, &button_map)
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn build_gtk_warning_dialog(title: &str, message: &str) -> gtk::MessageDialog {
    use gtk::prelude::*;

    let dialog = gtk::MessageDialog::new(
        None::<&gtk::Window>,
        gtk::DialogFlags::MODAL,
        gtk::MessageType::Warning,
        gtk::ButtonsType::Ok,
        title,
    );
    dialog.set_title(title);
    dialog.set_secondary_text(Some(message));
    if let Some(accessible) = dialog.accessible() {
        // Override GtkMessageDialog's stock level name ("Warning") so AT-SPI
        // reports the actual dialog title.
        accessible.set_name(title);
    }
    dialog.set_default_response(gtk::ResponseType::Ok);
    dialog.set_position(gtk::WindowPosition::Center);
    dialog
}

/// Show a modal single-OK native warning dialog that does not depend on any
/// open WebView or launcher panel, blocking until the user dismisses it.
pub(crate) fn show_warning_blocking(title: &str, message: &str) {
    #[cfg(windows)]
    {
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title(title)
            .set_description(message)
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(mtm) = MainThreadMarker::new() {
            let _ = run_native_alert(mtm, title, message, "OK", None);
            return;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let title = title.to_owned();
        let message = message.to_owned();
        crate::macos_terminate::macos_dispatch_main_async(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                let _ = run_native_alert(mtm, &title, &message, "OK", None);
            } else {
                tracing::warn!(title, message, "native warning dialog ran off main thread");
            }
            let _ = tx.send(());
        });
        let _ = rx.recv();
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gtk::prelude::*;

        if !gtk::is_initialized() {
            tracing::warn!(title, message, "GTK unavailable for native warning dialog");
            return;
        }
        if gtk::is_initialized_main_thread() {
            let dialog = build_gtk_warning_dialog(title, message);
            dialog.show_all();
            dialog.present();
            let response = dialog.run();
            if response != gtk::ResponseType::DeleteEvent {
                // SAFETY: `dialog.run()` has returned and `dialog` is not
                // accessed again after destruction.
                unsafe {
                    dialog.destroy();
                }
            }
            return;
        }

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let title = title.to_owned();
        let message = message.to_owned();
        gtk::glib::MainContext::default().invoke(move || {
            let dialog = build_gtk_warning_dialog(&title, &message);
            let pending = Rc::new(RefCell::new(Some(tx)));

            let pending_for_response = Rc::clone(&pending);
            dialog.connect_response(move |dialog, response| {
                if let Some(tx) = pending_for_response.borrow_mut().take() {
                    if response != gtk::ResponseType::DeleteEvent {
                        // SAFETY: GTK's async dialog pattern; `pending` is
                        // already drained so `connect_destroy` is a no-op and
                        // `dialog` is not accessed again after destruction.
                        unsafe {
                            dialog.destroy();
                        }
                    }
                    let _ = tx.send(());
                }
            });

            let pending_for_destroy = pending;
            dialog.connect_destroy(move |_| {
                if let Some(tx) = pending_for_destroy.borrow_mut().take() {
                    let _ = tx.send(());
                }
            });

            dialog.show_all();
            dialog.present();
        });
        let _ = rx.recv();
    }
    #[cfg(not(any(
        target_os = "macos",
        windows,
        target_os = "linux",
        target_os = "freebsd"
    )))]
    {
        tracing::warn!(
            title,
            message,
            "native warning dialog unavailable on this platform"
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn plugin_dialog_answers_return_to_the_main_thread() {
        let production = include_str!("native_dialog.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let confirm = production
            .split("pub(crate) fn confirm(")
            .nth(1)
            .unwrap()
            .split("pub(crate) fn close_window(")
            .next()
            .unwrap();
        let close_plugin_arm = production
            .split("pub(crate) fn close_window(")
            .nth(1)
            .unwrap()
            .split("#[cfg(not(any(target_os = \"macos\", target_os = \"linux\", target_os = \"freebsd\")))]")
            .nth(1)
            .unwrap()
            .split("fn dispatch_result(")
            .next()
            .unwrap();
        assert!(confirm.contains("dispatch_result(&app, answer, on_result)"));
        assert!(close_plugin_arm.contains("dispatch_result("));
        assert!(production.contains("app.run_on_main_thread(move || on_result(answer))"));
    }

    #[test]
    fn gtk_close_window_sets_safe_default_focus_and_accessible_name() {
        let production = include_str!("native_dialog.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let gtk_arm = production
            .split("pub(crate) fn close_window(")
            .nth(1)
            .unwrap()
            .split("#[cfg(any(target_os = \"linux\", target_os = \"freebsd\"))]")
            .nth(1)
            .unwrap()
            .split("#[cfg(not(any(target_os = \"macos\", target_os = \"linux\", target_os = \"freebsd\")))]")
            .next()
            .unwrap();
        let set_title = gtk_arm
            .find("dialog.set_title(CLOSE_WINDOW_TITLE)")
            .unwrap();
        let set_name = gtk_arm
            .find("accessible.set_name(CLOSE_WINDOW_TITLE)")
            .unwrap();
        assert!(
            set_title < set_name,
            "window title must be set before overriding ATK accessible name"
        );
        let show_all = gtk_arm.find("dialog.show_all()").unwrap();
        let grab_focus = gtk_arm.find("keep.grab_focus()").unwrap();
        assert!(
            show_all < grab_focus,
            "Keep Window must grab focus after show_all"
        );
        assert!(gtk_arm.contains("dialog.set_default_response(gtk::ResponseType::Yes)"));
        assert!(gtk_arm.contains("dialog.connect_destroy("));
        assert!(
            !gtk_arm.contains("dialog.close()"),
            "GTK close_window must destroy synchronously instead of queueing gtk_window_close"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn gtk_close_window_response_matrix_and_once_semantics() {
        use std::cell::RefCell;

        use super::{take_gtk_close_destroy, take_gtk_close_response, GtkCloseOutcome};

        let pending = RefCell::new(Some("quit"));
        assert_eq!(
            take_gtk_close_response(&pending, gtk::ResponseType::No),
            Some((
                GtkCloseOutcome {
                    close: true,
                    destroy_dialog: true,
                },
                "quit"
            ))
        );
        assert_eq!(
            take_gtk_close_response(&pending, gtk::ResponseType::No),
            None,
            "duplicate response must be ignored"
        );
        assert_eq!(
            take_gtk_close_destroy(&pending),
            None,
            "destroy after handled response must be a no-op"
        );

        for safe in [
            gtk::ResponseType::Yes,
            gtk::ResponseType::Cancel,
            gtk::ResponseType::None,
            gtk::ResponseType::Ok,
            gtk::ResponseType::Close,
            gtk::ResponseType::Other(0),
        ] {
            let pending = RefCell::new(Some("keep"));
            assert_eq!(
                take_gtk_close_response(&pending, safe),
                Some((
                    GtkCloseOutcome {
                        close: false,
                        destroy_dialog: true,
                    },
                    "keep"
                )),
                "{safe:?} must keep the window and destroy the dialog"
            );
            assert_eq!(take_gtk_close_destroy(&pending), None);
        }

        let delete_pending = RefCell::new(Some("delete"));
        assert_eq!(
            take_gtk_close_response(&delete_pending, gtk::ResponseType::DeleteEvent),
            Some((
                GtkCloseOutcome {
                    close: false,
                    destroy_dialog: false,
                },
                "delete"
            ))
        );
        assert_eq!(take_gtk_close_destroy(&delete_pending), None);

        let destroy_pending = RefCell::new(Some("direct-destroy"));
        assert_eq!(
            take_gtk_close_destroy(&destroy_pending),
            Some("direct-destroy")
        );
        assert_eq!(
            take_gtk_close_response(&destroy_pending, gtk::ResponseType::No),
            None
        );
        assert_eq!(take_gtk_close_destroy(&destroy_pending), None);
    }

    #[test]
    fn alert_cancel_key_equivalent_matches_escape_and_cmd_dot() {
        use super::is_alert_cancel_key_equivalent;

        assert!(is_alert_cancel_key_equivalent("", 53, false));
        assert!(is_alert_cancel_key_equivalent("\u{1b}", 53, false));
        assert!(is_alert_cancel_key_equivalent("\u{1b}", 0, false));
        assert!(is_alert_cancel_key_equivalent(".", 47, true));

        assert!(!is_alert_cancel_key_equivalent(".", 47, false));
        assert!(!is_alert_cancel_key_equivalent("a", 0, false));
        assert!(!is_alert_cancel_key_equivalent("\r", 36, false));
        assert!(!is_alert_cancel_key_equivalent("q", 12, true));
    }

    #[test]
    fn alert_cancel_key_event_ignores_lock_keys_and_rejects_extra_modifiers() {
        use super::{is_alert_cancel_key_event, COMMAND_MODIFIER_FLAG};

        const CAPS_LOCK: usize = 1 << 16;
        const SHIFT: usize = 1 << 17;
        const CONTROL: usize = 1 << 18;
        const OPTION: usize = 1 << 19;
        const NUMERIC_PAD: usize = 1 << 21;
        const FUNCTION: usize = 1 << 23;
        const DEVICE_BITS: usize = 0x0100;

        assert!(is_alert_cancel_key_event(53, Some("\u{1b}"), 0));
        assert!(is_alert_cancel_key_event(
            53,
            None,
            CAPS_LOCK | NUMERIC_PAD | FUNCTION | DEVICE_BITS
        ));
        assert!(is_alert_cancel_key_event(
            47,
            Some("."),
            COMMAND_MODIFIER_FLAG | CAPS_LOCK | NUMERIC_PAD | FUNCTION | DEVICE_BITS
        ));

        assert!(!is_alert_cancel_key_event(53, Some("\u{1b}"), SHIFT));
        assert!(!is_alert_cancel_key_event(53, Some("\u{1b}"), CONTROL));
        assert!(!is_alert_cancel_key_event(53, Some("\u{1b}"), OPTION));
        assert!(!is_alert_cancel_key_event(
            53,
            Some("\u{1b}"),
            COMMAND_MODIFIER_FLAG
        ));
        assert!(!is_alert_cancel_key_event(
            47,
            Some("."),
            COMMAND_MODIFIER_FLAG | OPTION
        ));
        assert!(!is_alert_cancel_key_event(
            47,
            Some("."),
            COMMAND_MODIFIER_FLAG | SHIFT
        ));
        assert!(!is_alert_cancel_key_event(47, Some("."), 0));
    }

    #[test]
    fn macos_alert_response_mapping_fails_safe_for_unknown_codes() {
        use super::{map_macos_alert_response, UnconfirmedCloseChoice};

        let three_buttons = [
            (1000, UnconfirmedCloseChoice::KeepEditing),
            (1001, UnconfirmedCloseChoice::KeepOnDeviceAndClose),
            (1002, UnconfirmedCloseChoice::CloseWithoutEdits),
        ];
        assert_eq!(
            map_macos_alert_response(1000, &three_buttons),
            UnconfirmedCloseChoice::KeepEditing
        );
        assert_eq!(
            map_macos_alert_response(1001, &three_buttons),
            UnconfirmedCloseChoice::KeepOnDeviceAndClose
        );
        assert_eq!(
            map_macos_alert_response(1002, &three_buttons),
            UnconfirmedCloseChoice::CloseWithoutEdits
        );
        for safe in [0, -1, -1000, -1001, 1003] {
            assert_eq!(
                map_macos_alert_response(safe, &three_buttons),
                UnconfirmedCloseChoice::KeepEditing
            );
        }

        let two_buttons = [
            (1000, UnconfirmedCloseChoice::KeepEditing),
            (1001, UnconfirmedCloseChoice::CloseWithoutEdits),
        ];
        assert_eq!(
            map_macos_alert_response(1001, &two_buttons),
            UnconfirmedCloseChoice::CloseWithoutEdits
        );
        assert_eq!(
            map_macos_alert_response(1002, &two_buttons),
            UnconfirmedCloseChoice::KeepEditing
        );
    }

    #[test]
    fn custom_button_response_mapping_fails_safe_on_cancel_and_mismatches() {
        use super::{
            map_custom_button_choice, resolve_discard_label, UnconfirmedCloseChoice,
            UNCONFIRMED_CLOSE_WITHOUT_EDITS, UNCONFIRMED_KEEP_EDITING, UNCONFIRMED_KEEP_ON_DEVICE,
        };

        assert_eq!(resolve_discard_label("  "), UNCONFIRMED_CLOSE_WITHOUT_EDITS);
        assert_eq!(
            resolve_discard_label("Quit without these edits"),
            "Quit without these edits"
        );

        let discard = "Close without these edits";
        assert_eq!(
            map_custom_button_choice(Some(UNCONFIRMED_KEEP_EDITING), true, discard),
            UnconfirmedCloseChoice::KeepEditing
        );
        assert_eq!(
            map_custom_button_choice(Some(UNCONFIRMED_KEEP_ON_DEVICE), true, discard),
            UnconfirmedCloseChoice::KeepOnDeviceAndClose
        );
        assert_eq!(
            map_custom_button_choice(Some(discard), true, discard),
            UnconfirmedCloseChoice::CloseWithoutEdits
        );
        assert_eq!(
            map_custom_button_choice(None, true, discard),
            UnconfirmedCloseChoice::KeepEditing
        );
        assert_eq!(
            map_custom_button_choice(Some("Unexpected"), true, discard),
            UnconfirmedCloseChoice::KeepEditing
        );

        // When keep-on-device is disabled, its button label must never select KeepOnDeviceAndClose.
        assert_eq!(
            map_custom_button_choice(Some(UNCONFIRMED_KEEP_ON_DEVICE), false, discard),
            UnconfirmedCloseChoice::KeepEditing
        );
        assert_eq!(
            map_custom_button_choice(Some(discard), false, discard),
            UnconfirmedCloseChoice::CloseWithoutEdits
        );
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn gtk_unconfirmed_response_matrix_and_once_semantics() {
        use std::cell::RefCell;

        use super::{
            take_gtk_unconfirmed_destroy, take_gtk_unconfirmed_response, GtkUnconfirmedOutcome,
            UnconfirmedCloseChoice,
        };

        let pending = RefCell::new(Some("keep-device"));
        assert_eq!(
            take_gtk_unconfirmed_response(&pending, gtk::ResponseType::Other(1), true),
            Some((
                GtkUnconfirmedOutcome {
                    choice: UnconfirmedCloseChoice::KeepOnDeviceAndClose,
                    destroy_dialog: true,
                },
                "keep-device"
            ))
        );
        assert_eq!(
            take_gtk_unconfirmed_response(&pending, gtk::ResponseType::Reject, true),
            None
        );
        assert_eq!(take_gtk_unconfirmed_destroy(&pending), None);

        // With keep-on-device unavailable, Other(1) must fall back to KeepEditing.
        let pending = RefCell::new(Some("no-keep"));
        assert_eq!(
            take_gtk_unconfirmed_response(&pending, gtk::ResponseType::Other(1), false),
            Some((
                GtkUnconfirmedOutcome {
                    choice: UnconfirmedCloseChoice::KeepEditing,
                    destroy_dialog: true,
                },
                "no-keep"
            ))
        );

        let pending = RefCell::new(Some("discard"));
        assert_eq!(
            take_gtk_unconfirmed_response(&pending, gtk::ResponseType::Reject, false),
            Some((
                GtkUnconfirmedOutcome {
                    choice: UnconfirmedCloseChoice::CloseWithoutEdits,
                    destroy_dialog: true,
                },
                "discard"
            ))
        );

        for safe in [
            gtk::ResponseType::Yes,
            gtk::ResponseType::No,
            gtk::ResponseType::Cancel,
            gtk::ResponseType::Ok,
            gtk::ResponseType::Close,
            gtk::ResponseType::None,
            gtk::ResponseType::Other(99),
        ] {
            let pending = RefCell::new(Some("keep"));
            assert_eq!(
                take_gtk_unconfirmed_response(&pending, safe, true),
                Some((
                    GtkUnconfirmedOutcome {
                        choice: UnconfirmedCloseChoice::KeepEditing,
                        destroy_dialog: true,
                    },
                    "keep"
                ))
            );
        }

        let delete_pending = RefCell::new(Some("delete"));
        assert_eq!(
            take_gtk_unconfirmed_response(&delete_pending, gtk::ResponseType::DeleteEvent, true),
            Some((
                GtkUnconfirmedOutcome {
                    choice: UnconfirmedCloseChoice::KeepEditing,
                    destroy_dialog: false,
                },
                "delete"
            ))
        );
        assert_eq!(take_gtk_unconfirmed_destroy(&delete_pending), None);
    }
}
