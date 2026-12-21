//! macOS application termination hook and main-queue GCD dispatch.
//!
//! Tao installs `TaoAppDelegateParent` as `NSApp.delegate()` without an
//! `applicationShouldTerminate:` method, so Dock Quit, AppleScript quit, and
//! system logout bypass Tauri's `ExitRequested` handler. This module attaches
//! `applicationShouldTerminate:` directly onto that live delegate class and
//! refreshes AppKit's cached selector flags without replacing Tao's delegate.
//!
//! All `replyToApplicationShouldTerminate:` calls and modal alerts ride
//! libSystem's `dispatch_async_f` on `_dispatch_main_q` instead of Tao's
//! `run_on_main_thread`, avoiding recursive re-entry into Tao's event-handler
//! callback mutex during nested AppKit modal loops.

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::marker::{PhantomData, PhantomPinned};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

use objc2::ffi::NSUInteger;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{sel, MainThreadMarker};
use objc2_app_kit::NSApplication;
use tauri::AppHandle;

const NS_TERMINATE_CANCEL: NSUInteger = 0;
const NS_TERMINATE_NOW: NSUInteger = 1;
const NS_TERMINATE_LATER: NSUInteger = 2;

static MACOS_TERMINATE_APP: OnceLock<AppHandle> = OnceLock::new();

#[repr(C)]
struct DispatchQueueOpaque {
    _data: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

extern "C" {
    static _dispatch_main_q: DispatchQueueOpaque;
    fn dispatch_async_f(
        queue: *const DispatchQueueOpaque,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

/// Schedule `f` asynchronously on macOS's main Grand Central Dispatch queue.
///
/// Using libSystem's `dispatch_async_f` bypasses Tao's `run_on_main_thread`
/// callback mutex so modal alerts and `replyToApplicationShouldTerminate:` can
/// execute on a fresh main-loop turn without re-entering Tao's handler lock.
pub(crate) fn macos_dispatch_main_async<F: FnOnce() + Send + 'static>(f: F) {
    extern "C" fn trampoline(context: *mut c_void) {
        if context.is_null() {
            return;
        }
        // SAFETY: `context` was allocated via `Box::into_raw` below and
        // libdispatch invokes `trampoline` exactly once for this pointer.
        let task: Box<Box<dyn FnOnce() + Send>> =
            unsafe { Box::from_raw(context as *mut Box<dyn FnOnce() + Send>) };
        let inner: Box<dyn FnOnce() + Send> = *task;
        if catch_unwind(AssertUnwindSafe(move || inner())).is_err() {
            tracing::error!("panic caught inside macOS main-queue dispatch");
        }
    }

    let boxed: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(f));
    let context = Box::into_raw(boxed) as *mut c_void;
    // SAFETY: `_dispatch_main_q` is libSystem's static main queue symbol and
    // `trampoline` reclaims `context` exactly once on the main queue.
    unsafe {
        dispatch_async_f(std::ptr::addr_of!(_dispatch_main_q), context, trampoline);
    }
}

/// Attach `applicationShouldTerminate:` to Tao's `NSApp` delegate class on the
/// main thread.
///
/// Leaves the delegate untouched and logs a warning if called off the main
/// thread, if `NSApp` has no delegate, if the delegate class name differs from
/// `TaoAppDelegateParent`, or if `applicationShouldTerminate:` is already
/// present.
pub(crate) fn install_application_should_terminate_hook(app: AppHandle) {
    let _ = MACOS_TERMINATE_APP.set(app);
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::warn!("applicationShouldTerminate: hook must be installed on the main thread");
        return;
    };
    let ns_app = NSApplication::sharedApplication(mtm);
    let Some(delegate) = ns_app.delegate() else {
        tracing::warn!("NSApplication has no delegate; skipping applicationShouldTerminate: hook");
        return;
    };
    let delegate_obj: &AnyObject = (*delegate).as_ref();
    let cls = delegate_obj.class();
    if cls.name() != c"TaoAppDelegateParent" {
        tracing::warn!(
            class = %cls.name().to_string_lossy(),
            "unexpected NSApplication delegate class; skipping applicationShouldTerminate: hook"
        );
        return;
    }
    if cls
        .instance_method(sel!(applicationShouldTerminate:))
        .is_some()
    {
        tracing::warn!(
            "TaoAppDelegateParent already implements applicationShouldTerminate:; skipping hook"
        );
        return;
    }

    // SAFETY: Objective-C method implementations are stored as erased `Imp`
    // function pointers matching the `Q@:@` encoding registered below.
    let imp: Imp = unsafe {
        std::mem::transmute::<
            unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> NSUInteger,
            Imp,
        >(application_should_terminate)
    };
    // SAFETY: `cls` is the live `TaoAppDelegateParent` class verified above to
    // lack `applicationShouldTerminate:`, and `imp` matches `Q@:@`.
    let added = unsafe {
        objc2::ffi::class_addMethod(
            cls as *const AnyClass as *mut AnyClass,
            sel!(applicationShouldTerminate:),
            imp,
            c"Q@:@".as_ptr(),
        )
    };
    if !added.as_bool() {
        tracing::warn!("class_addMethod failed for applicationShouldTerminate:");
        return;
    }

    // AppKit caches `respondsToSelector:` delegate flags when `setDelegate:`
    // runs; keep the strong `Retained` delegate alive across clear and re-set
    // so AppKit refreshes the cache without deallocating Tao's delegate.
    ns_app.setDelegate(None);
    ns_app.setDelegate(Some(&delegate));
}

/// Complete a deferred `NSTerminateLater` cycle on macOS's main GCD queue.
pub(crate) fn reply_to_application_should_terminate(should_terminate: bool) {
    macos_dispatch_main_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            tracing::warn!(
                should_terminate,
                "replyToApplicationShouldTerminate: ran off the main thread"
            );
            return;
        };
        NSApplication::sharedApplication(mtm).replyToApplicationShouldTerminate(should_terminate);
    });
}

unsafe extern "C-unwind" fn application_should_terminate(
    _this: *mut AnyObject,
    _cmd: Sel,
    _sender: *mut AnyObject,
) -> NSUInteger {
    let result = catch_unwind(|| {
        let Some(app) = MACOS_TERMINATE_APP.get() else {
            return NS_TERMINATE_CANCEL;
        };
        match crate::close_preflight::handle_macos_should_terminate(app) {
            0 => NS_TERMINATE_CANCEL,
            1 => NS_TERMINATE_NOW,
            2 => NS_TERMINATE_LATER,
            other => {
                tracing::warn!(
                    code = other,
                    "unexpected applicationShouldTerminate code; cancelling termination"
                );
                NS_TERMINATE_CANCEL
            }
        }
    });
    match result {
        Ok(code) => code,
        Err(_) => {
            tracing::error!("panic caught in applicationShouldTerminate:; cancelling termination");
            NS_TERMINATE_CANCEL
        }
    }
}
