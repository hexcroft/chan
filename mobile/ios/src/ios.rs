//! iOS entry and native back gesture for the shared mobile runtime.

/// RAII guard that settles a back-confirmation request as `false` if the
/// main-thread presentation closure returns early, panics, or is dropped
/// before UIKit confirms presentation.
struct SettleOnDrop<F: FnOnce()> {
    on_drop: Option<F>,
}

impl<F: FnOnce()> SettleOnDrop<F> {
    fn new(on_drop: F) -> Self {
        Self {
            on_drop: Some(on_drop),
        }
    }

    fn disarm(&mut self) {
        self.on_drop = None;
    }
}

impl<F: FnOnce()> Drop for SettleOnDrop<F> {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

/// Snapshot of the host `UIViewController` readiness checks required before
/// asking UIKit to present a `UIAlertController`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HostPresentationState {
    has_host: bool,
    has_presented_vc: bool,
    has_attached_window: bool,
    is_being_dismissed: bool,
    is_being_presented: bool,
}

/// Whether UIKit's host view controller is eligible to present a modal alert
/// without silently dropping the presentation.
fn host_can_present_back_confirm(state: HostPresentationState) -> bool {
    state.has_host
        && !state.has_presented_vc
        && state.has_attached_window
        && !state.is_being_dismissed
        && !state.is_being_presented
}

/// Whether UIKit accepted `presentViewController:animated:completion:` for the
/// newly created alert controller.
fn presentation_accepted(
    after_presented_matches_alert: bool,
    alert_has_presenting_vc: bool,
) -> bool {
    after_presented_matches_alert || alert_has_presenting_vc
}

#[cfg(target_os = "ios")]
mod native {
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use block2::RcBlock;
    use tauri::Manager;

    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
    use objc2::{class, define_class, extern_methods, msg_send, sel};
    use objc2_foundation::NSString;

    use super::{
        host_can_present_back_confirm, presentation_accepted, HostPresentationState, SettleOnDrop,
    };

    #[link(name = "UIKit", kind = "framework")]
    extern "C" {}

    /// The app handle for the back gesture: set once in setup, read when
    /// the swipe ends for the life of the process.
    static BACK_APP: OnceLock<tauri::AppHandle> = OnceLock::new();

    /// Whether the back gesture installed on `"main"`'s `UIWindow`. Checked and
    /// set inside the `with_webview` main-thread closure so a windowless early
    /// call cannot mark installation done prematurely.
    static BACK_GESTURE_DONE: AtomicBool = AtomicBool::new(false);

    /// Address of the `UIWindow` that already carries our recognizer, preventing
    /// duplicate attachment if setup and page load enqueue concurrent closures.
    static ATTACHED_UI_WINDOW: AtomicUsize = AtomicUsize::new(0);

    static BACK_GESTURE_TARGET: OnceLock<Retained<BackGestureTarget>> = OnceLock::new();
    static BACK_GESTURE_DELEGATE: OnceLock<Retained<BackGestureDelegate>> = OnceLock::new();

    /// Retained `UIAlertController` pointer confined to UIKit's main thread.
    /// Every store, comparison, dismissal, and release runs inside a main-thread
    /// `with_webview` closure or UIKit action handler.
    struct MainAlert(NonNull<AnyObject>);

    // SAFETY: main-thread confinement; all reads, ObjC messages, and drops run
    // exclusively on UIKit's main thread.
    unsafe impl Send for MainAlert {}

    struct ActiveBackConfirm {
        request_id: u64,
        alert: MainAlert,
        settled: Arc<AtomicBool>,
    }

    static ACTIVE_BACK_CONFIRM: Mutex<Option<ActiveBackConfirm>> = Mutex::new(None);

    /// Monotonic watermark of dismissed back-confirm requests so a dismiss arriving
    /// before a queued `with_webview` presentation closure runs suppresses the stale
    /// alert cleanly instead of presenting it over a newer page.
    static LAST_DISMISSED_BACK_CONFIRM: AtomicU64 = AtomicU64::new(0);

    /// Run the iOS app with this crate's Tauri context and native adapter.
    pub fn run() {
        chan_mobile::run(tauri::generate_context!(), |app| {
            Arc::new(crate::platform::IosPlatform::new(app))
        });
    }

    #[tauri::mobile_entry_point]
    pub fn ios_entry() {
        run();
    }

    pub(crate) fn stash_back_app(app: &tauri::AppHandle) {
        let _ = BACK_APP.set(app.clone());
    }

    /// Install the native back affordance on `"main"`'s `UIWindow` if it is not
    /// yet in place. Dispatches onto `"main"`'s `WKWebView` so `BACK_GESTURE_DONE`
    /// flips only after a non-null `UIWindow` receives the recognizer.
    pub(crate) fn ensure_back_gesture() {
        if BACK_GESTURE_DONE.load(Ordering::SeqCst) {
            return;
        }
        let Some(app) = BACK_APP.get() else {
            tracing::warn!("iOS back gesture checked before app handle was stored");
            return;
        };
        let Some(main) = app.get_webview_window("main") else {
            tracing::warn!("iOS back gesture found no main webview window");
            return;
        };
        if let Err(error) = main.with_webview(|wv| {
            install_back_gesture_on_webview(wv.inner());
        }) {
            tracing::warn!(%error, "scheduling iOS back gesture on main webview failed");
        }
    }

    /// Request leaving the current page for Computers unless the main WebView
    /// already shows the launcher. Returns immediately on the UIKit main thread
    /// while the shared runtime drains unconfirmed edits asynchronously.
    fn back_to_computers(app: &tauri::AppHandle) {
        match chan_mobile::main_is_launcher(app) {
            Ok(true) => {}
            Ok(false) => chan_mobile::request_back_to_computers(app),
            Err(_) => tracing::warn!("iOS back gesture has no committed main page"),
        }
    }

    fn settle_back_confirm_once(
        app: &tauri::AppHandle,
        request_id: u64,
        settled: &AtomicBool,
        proceed: bool,
    ) {
        if !settled.swap(true, Ordering::AcqRel) {
            chan_mobile::settle_back_confirm(app, request_id, proceed);
        }
    }

    /// Release the stored alert reference if it still belongs to `request_id`.
    /// Must run on UIKit's main thread because dropping the retained pointer may
    /// deallocate the `UIAlertController`.
    fn clear_active_back_confirm_if(request_id: u64) {
        let taken = {
            let mut slot = ACTIVE_BACK_CONFIRM
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if slot
                .as_ref()
                .is_some_and(|active| active.request_id == request_id)
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(active) = taken {
            // SAFETY: `active.alert` owns the +1 transferred from
            // `Retained::into_raw`, reclaimed here on UIKit's main thread.
            drop(unsafe { Retained::from_raw(active.alert.0.as_ptr()) });
        }
    }

    /// Present a native `UIAlertController` over the main WebView's view controller
    /// for an unverified or legacy back-to-Computers leave. Settles `false` via
    /// `SettleOnDrop` if the queued closure drops, the host controller cannot
    /// present, or UIKit rejects presentation, so `BackRequestState` never wedges.
    pub(crate) fn show_back_confirm(
        app: &tauri::AppHandle,
        request_id: u64,
        title: &str,
        message: &str,
    ) -> Result<(), String> {
        let window = app
            .get_webview_window("main")
            .ok_or_else(|| "the app's WebView is unavailable".to_string())?;
        let app_for_ui = app.clone();
        let title = title.to_owned();
        let message = message.to_owned();
        let settled = Arc::new(AtomicBool::new(false));
        let mut settle_guard = SettleOnDrop::new({
            let app = app_for_ui.clone();
            let settled = Arc::clone(&settled);
            move || {
                settle_back_confirm_once(&app, request_id, &settled, false);
            }
        });
        window
            .with_webview(move |webview| {
                if LAST_DISMISSED_BACK_CONFIRM.load(Ordering::Acquire) >= request_id {
                    return;
                }
                // SAFETY: Tauri runs this closure on UIKit's main thread with the
                // live view controller hosting the WKWebView. Every UIKit pointer
                // is null-checked before dereferencing, action blocks catch panics
                // before returning to ObjC, and the retained alert pointer is
                // stored and reclaimed on the main thread only.
                unsafe {
                    let host_ptr = webview.view_controller().cast::<AnyObject>();
                    if host_ptr.is_null() {
                        return;
                    }
                    let host = &*host_ptr;
                    let presented: *mut AnyObject = msg_send![host, presentedViewController];
                    let view_ptr: *mut AnyObject = msg_send![host, view];
                    let view_window: *mut AnyObject = if view_ptr.is_null() {
                        std::ptr::null_mut()
                    } else {
                        msg_send![&*view_ptr, window]
                    };
                    let is_being_dismissed: bool = msg_send![host, isBeingDismissed];
                    let is_being_presented: bool = msg_send![host, isBeingPresented];
                    if !host_can_present_back_confirm(HostPresentationState {
                        has_host: true,
                        has_presented_vc: !presented.is_null(),
                        has_attached_window: !view_ptr.is_null() && !view_window.is_null(),
                        is_being_dismissed,
                        is_being_presented,
                    }) {
                        return;
                    }
                    let ns_title = NSString::from_str(&title);
                    let ns_message = NSString::from_str(&message);
                    // UIAlertControllerStyleAlert == 1, stable UIKit constant.
                    let alert: Option<Retained<AnyObject>> = msg_send![
                        class!(UIAlertController),
                        alertControllerWithTitle: &*ns_title,
                        message: &*ns_message,
                        preferredStyle: 1isize
                    ];
                    let Some(alert) = alert else {
                        return;
                    };
                    let keep_app = app_for_ui.clone();
                    let keep_settled = Arc::clone(&settled);
                    let keep_handler = RcBlock::new(move |_action: *mut AnyObject| {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            clear_active_back_confirm_if(request_id);
                            settle_back_confirm_once(&keep_app, request_id, &keep_settled, false);
                        }));
                    });
                    let keep_title = NSString::from_str("Keep editing");
                    // UIAlertActionStyleCancel == 1, stable UIKit constant.
                    let keep_action: Option<Retained<AnyObject>> = msg_send![
                        class!(UIAlertAction),
                        actionWithTitle: &*keep_title,
                        style: 1isize,
                        handler: &*keep_handler
                    ];
                    let leave_app = app_for_ui.clone();
                    let leave_settled = Arc::clone(&settled);
                    let leave_handler = RcBlock::new(move |_action: *mut AnyObject| {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            clear_active_back_confirm_if(request_id);
                            settle_back_confirm_once(&leave_app, request_id, &leave_settled, true);
                        }));
                    });
                    let leave_title = NSString::from_str("Leave without these edits");
                    // UIAlertActionStyleDestructive == 2, stable UIKit constant.
                    let leave_action: Option<Retained<AnyObject>> = msg_send![
                        class!(UIAlertAction),
                        actionWithTitle: &*leave_title,
                        style: 2isize,
                        handler: &*leave_handler
                    ];
                    let (Some(keep_action), Some(leave_action)) = (keep_action, leave_action)
                    else {
                        return;
                    };
                    let _: () = msg_send![&*alert, addAction: &*keep_action];
                    let _: () = msg_send![&*alert, addAction: &*leave_action];
                    let _: () = msg_send![&*alert, setPreferredAction: &*keep_action];

                    let alert_ptr = Retained::into_raw(alert);
                    let previous = ACTIVE_BACK_CONFIRM
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .replace(ActiveBackConfirm {
                            request_id,
                            alert: MainAlert(NonNull::new(alert_ptr).expect("a live alert")),
                            settled: Arc::clone(&settled),
                        });
                    if let Some(prev) = previous {
                        settle_back_confirm_once(
                            &app_for_ui,
                            prev.request_id,
                            &prev.settled,
                            false,
                        );
                        drop(Retained::from_raw(prev.alert.0.as_ptr()));
                    }

                    let alert_ref: &AnyObject = &*alert_ptr;
                    let none: Option<&block2::Block<dyn Fn()>> = None;
                    let _: () = msg_send![
                        host,
                        presentViewController: alert_ref,
                        animated: true,
                        completion: none
                    ];
                    let after_presented: *mut AnyObject = msg_send![host, presentedViewController];
                    let presenting: *mut AnyObject = msg_send![alert_ref, presentingViewController];
                    if presentation_accepted(
                        std::ptr::eq(after_presented, alert_ptr),
                        !presenting.is_null(),
                    ) {
                        settle_guard.disarm();
                    } else {
                        clear_active_back_confirm_if(request_id);
                    }
                }
            })
            .map_err(|error| format!("showing back confirmation alert: {error}"))
    }

    /// Dismiss the active back-confirmation alert if it belongs to `request_id` and
    /// is still the controller's `presentedViewController`. Never dismisses an
    /// unrelated sheet or a newer request's alert.
    pub(crate) fn dismiss_back_confirm(app: &tauri::AppHandle, request_id: u64) {
        LAST_DISMISSED_BACK_CONFIRM.fetch_max(request_id, Ordering::AcqRel);
        let Some(window) = app.get_webview_window("main") else {
            return;
        };
        let app_for_ui = app.clone();
        let _ = window.with_webview(move |webview| {
            let active = {
                let mut slot = ACTIVE_BACK_CONFIRM
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if slot
                    .as_ref()
                    .is_some_and(|entry| entry.request_id == request_id)
                {
                    slot.take()
                } else {
                    None
                }
            };
            let Some(active) = active else {
                return;
            };
            // SAFETY: main-thread confinement; `active.alert` owns the +1
            // transferred at presentation and is compared only by pointer identity
            // against `host.presentedViewController` before dismissing.
            unsafe {
                let host_ptr = webview.view_controller().cast::<AnyObject>();
                let alert_ptr = active.alert.0.as_ptr();
                if !host_ptr.is_null() {
                    let host = &*host_ptr;
                    let presented: *mut AnyObject = msg_send![host, presentedViewController];
                    if std::ptr::eq(presented, alert_ptr) {
                        let none: Option<&block2::Block<dyn Fn()>> = None;
                        let _: () = msg_send![
                            host,
                            dismissViewControllerAnimated: false,
                            completion: none
                        ];
                    }
                }
                settle_back_confirm_once(&app_for_ui, active.request_id, &active.settled, false);
                drop(Retained::from_raw(alert_ptr));
            }
        });
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; the target holds
        // no ivars and implements no Drop.
        #[unsafe(super(NSObject))]
        struct BackGestureTarget;

        unsafe impl NSObjectProtocol for BackGestureTarget {}

        impl BackGestureTarget {
            /// Left-edge swipe ended: navigate home. The recognizer fires on
            /// the main thread; the sender is never null for action messages.
            #[unsafe(method(handleSwipe:))]
            fn handle_swipe(&self, recognizer: *mut AnyObject) {
                if recognizer.is_null() {
                    return;
                }
                // UIGestureRecognizerStateEnded == 3, stable API contract.
                // AnyObject keeps UIKit out of the dependency list.
                let state: isize = unsafe { msg_send![&*recognizer, state] };
                if state != 3 {
                    return;
                }
                let Some(app) = BACK_APP.get() else {
                    tracing::warn!("back gesture with no app handle yet");
                    return;
                };
                back_to_computers(app);
            }
        }
    );

    impl BackGestureTarget {
        extern_methods!(
            // SAFETY: `new` allocates and runs NSObject's designated
            // initializer; the target holds no ivars.
            #[unsafe(method(new))]
            fn new() -> Retained<Self>;
        );
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; the delegate holds
        // no ivars and implements no Drop.
        #[unsafe(super(NSObject))]
        struct BackGestureDelegate;

        unsafe impl NSObjectProtocol for BackGestureDelegate {}

        impl BackGestureDelegate {
            /// Allow the left-edge recognizer to arbitrate simultaneously with
            /// WKWebView's internal pan and scroll recognizers.
            #[unsafe(method(gestureRecognizer:shouldRecognizeSimultaneouslyWithGestureRecognizer:))]
            fn should_recognize_simultaneously(
                &self,
                gesture_recognizer: *mut AnyObject,
                other_gesture_recognizer: *mut AnyObject,
            ) -> bool {
                !gesture_recognizer.is_null() && !other_gesture_recognizer.is_null()
            }
        }
    );

    impl BackGestureDelegate {
        extern_methods!(
            // SAFETY: `new` allocates and runs NSObject's designated
            // initializer; the delegate holds no ivars.
            #[unsafe(method(new))]
            fn new() -> Retained<Self>;
        );
    }

    /// Attach the left-edge swipe recognizer to `"main"`'s owning `UIWindow`.
    /// Must run on the main thread inside `with_webview` so `[wk_webview window]`
    /// is valid and `BACK_GESTURE_DONE` reflects real attachment.
    fn install_back_gesture_on_webview(wk_webview_ptr: *mut std::ffi::c_void) {
        if BACK_GESTURE_DONE.load(Ordering::SeqCst) {
            return;
        }
        if wk_webview_ptr.is_null() {
            tracing::warn!("iOS back gesture received a null WKWebView pointer");
            return;
        }
        // SAFETY: `with_webview` runs on the main thread with a live WKWebView;
        // every UIKit object is null-checked before use, and target/delegate live
        // in OnceLock for the process lifetime.
        unsafe {
            let wk_webview = &*wk_webview_ptr.cast::<AnyObject>();
            let ui_window: *mut AnyObject = msg_send![wk_webview, window];
            if ui_window.is_null() {
                tracing::debug!("iOS back gesture deferred until main WKWebView has a UIWindow");
                return;
            }
            let window_addr = ui_window as usize;
            if ATTACHED_UI_WINDOW.load(Ordering::SeqCst) == window_addr {
                BACK_GESTURE_DONE.store(true, Ordering::SeqCst);
                return;
            }
            let target = BACK_GESTURE_TARGET.get_or_init(BackGestureTarget::new);
            let delegate = BACK_GESTURE_DELEGATE.get_or_init(BackGestureDelegate::new);
            let allocated: Allocated<AnyObject> =
                msg_send![class!(UIScreenEdgePanGestureRecognizer), alloc];
            if Allocated::as_ptr(&allocated).is_null() {
                tracing::warn!("allocating UIScreenEdgePanGestureRecognizer returned nil");
                return;
            }
            let swipe: Option<Retained<AnyObject>> = msg_send![
                allocated,
                initWithTarget: &**target,
                action: sel!(handleSwipe:)
            ];
            let Some(swipe) = swipe else {
                tracing::warn!("initializing UIScreenEdgePanGestureRecognizer returned nil");
                return;
            };
            // UIRectEdgeLeft == 1 << 1, stable API contract.
            let _: () = msg_send![&*swipe, setEdges: 2usize];
            let _: () = msg_send![&*swipe, setDelegate: &**delegate];
            let _: () = msg_send![&*ui_window, addGestureRecognizer: &*swipe];
            ATTACHED_UI_WINDOW.store(window_addr, Ordering::SeqCst);
            BACK_GESTURE_DONE.store(true, Ordering::SeqCst);
            tracing::info!("iOS back gesture installed on main UIWindow");
        }
    }
}

#[cfg(target_os = "ios")]
pub(crate) use native::{
    dismiss_back_confirm, ensure_back_gesture, show_back_confirm, stash_back_app,
};
#[cfg(target_os = "ios")]
pub use native::{ios_entry, run};

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    #[test]
    fn settle_on_drop_settles_false_on_early_drop_and_noop_when_disarmed() {
        let settled_count = Arc::new(AtomicUsize::new(0));
        let settled_proceed = Arc::new(AtomicBool::new(true));

        {
            let count = Arc::clone(&settled_count);
            let proceed = Arc::clone(&settled_proceed);
            let _guard = SettleOnDrop::new(move || {
                count.fetch_add(1, Ordering::AcqRel);
                proceed.store(false, Ordering::Release);
            });
        }
        assert_eq!(settled_count.load(Ordering::Acquire), 1);
        assert!(!settled_proceed.load(Ordering::Acquire));

        // Disarming after confirmed UIKit presentation skips drop settlement.
        {
            let count = Arc::clone(&settled_count);
            let mut guard = SettleOnDrop::new(move || {
                count.fetch_add(1, Ordering::AcqRel);
            });
            guard.disarm();
        }
        assert_eq!(settled_count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn host_presentation_readiness_and_acceptance_predicates_fail_closed() {
        let ready = HostPresentationState {
            has_host: true,
            has_presented_vc: false,
            has_attached_window: true,
            is_being_dismissed: false,
            is_being_presented: false,
        };
        assert!(host_can_present_back_confirm(ready));
        assert!(!host_can_present_back_confirm(HostPresentationState {
            has_host: false,
            ..ready
        }));
        assert!(!host_can_present_back_confirm(HostPresentationState {
            has_presented_vc: true,
            ..ready
        }));
        assert!(!host_can_present_back_confirm(HostPresentationState {
            has_attached_window: false,
            ..ready
        }));
        assert!(!host_can_present_back_confirm(HostPresentationState {
            is_being_dismissed: true,
            ..ready
        }));
        assert!(!host_can_present_back_confirm(HostPresentationState {
            is_being_presented: true,
            ..ready
        }));

        // UIKit acceptance requires either presentedViewController == alert
        // or a non-null alert.presentingViewController; neither means silent
        // rejection and must settle false via SettleOnDrop.
        assert!(!presentation_accepted(false, false));
        assert!(presentation_accepted(true, false));
        assert!(presentation_accepted(false, true));
        assert!(presentation_accepted(true, true));

        let cleared_active = Arc::new(AtomicBool::new(false));
        let settled_false = Arc::new(AtomicBool::new(false));
        {
            let sf = Arc::clone(&settled_false);
            let mut guard = SettleOnDrop::new(move || {
                sf.store(true, Ordering::Release);
            });
            if presentation_accepted(false, false) {
                guard.disarm();
            } else {
                cleared_active.store(true, Ordering::Release);
            }
        }
        assert!(cleared_active.load(Ordering::Acquire));
        assert!(settled_false.load(Ordering::Acquire));
    }
}
