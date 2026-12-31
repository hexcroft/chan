//! iOS / iPadOS hardware keyboard menu cleanup and priority key commands.
//!
//! UIKit's default main menu claims `Cmd+W` (`UIMenuClose` / Stage Manager
//! Close Window), `Cmd+P` (Print), `Cmd+Shift+[` / `Cmd+Shift+]` (`UIMenuFormat`
//! text alignment `Cmd+{` / `Cmd+}`), and `Cmd+F`/`G`/`Shift+G` (`UIMenuFind`)
//! before `WKWebView` delivers `keydown` to `key_bridge.js`. Strip the conflicting
//! system menus, keep standard edit and undo/redo, and claim `Cmd+W`, `Cmd+P`
//! and `Cmd+Shift+[`/`]` with `wantsPriorityOverSystemBehavior` so they route
//! back through `key_bridge.js` on `"main"`.

/// UIKit `UIKeyModifierFlags` bits from `<UIKit/UICommand.h>`.
pub(crate) const UI_KEY_MODIFIER_SHIFT: isize = 1 << 17;
pub(crate) const UI_KEY_MODIFIER_CONTROL: isize = 1 << 18;
pub(crate) const UI_KEY_MODIFIER_ALTERNATE: isize = 1 << 19;
pub(crate) const UI_KEY_MODIFIER_COMMAND: isize = 1 << 20;

const RELEVANT_MODIFIERS: isize = UI_KEY_MODIFIER_SHIFT
    | UI_KEY_MODIFIER_CONTROL
    | UI_KEY_MODIFIER_ALTERNATE
    | UI_KEY_MODIFIER_COMMAND;

/// Hardware keyboard chord claimed ahead of UIKit / iPadOS system behavior and
/// forwarded into `"main"`'s `WKWebView` as a synthetic `keydown` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PriorityChord {
    /// Unshifted base character passed to `UIKeyCommand`.
    pub(crate) input: &'static str,
    /// `UIKeyModifierFlags` bitmask passed to `UIKeyCommand`.
    pub(crate) modifier_flags: isize,
    /// Disable UIKit automatic RTL mirroring for directional bracket chords.
    pub(crate) disable_mirroring: bool,
    /// DOM `KeyboardEvent.key` forwarded into `"main"`.
    pub(crate) dom_key: &'static str,
    /// DOM `KeyboardEvent.code` forwarded into `"main"`.
    pub(crate) dom_code: &'static str,
    /// DOM `KeyboardEvent.shiftKey` forwarded into `"main"`.
    pub(crate) shift_key: bool,
}

/// Chords that Stage Manager, Print or `WKContentView` text editing can
/// intercept before `WKWebView` delivers `keydown` to `key_bridge.js`.
pub(crate) const PRIORITY_CHORDS: &[PriorityChord] = &[
    PriorityChord {
        input: "p",
        modifier_flags: UI_KEY_MODIFIER_COMMAND,
        disable_mirroring: false,
        dom_key: "p",
        dom_code: "KeyP",
        shift_key: false,
    },
    PriorityChord {
        input: "w",
        modifier_flags: UI_KEY_MODIFIER_COMMAND,
        disable_mirroring: false,
        dom_key: "w",
        dom_code: "KeyW",
        shift_key: false,
    },
    PriorityChord {
        input: "[",
        modifier_flags: UI_KEY_MODIFIER_COMMAND | UI_KEY_MODIFIER_SHIFT,
        disable_mirroring: true,
        dom_key: "{",
        dom_code: "BracketLeft",
        shift_key: true,
    },
    PriorityChord {
        input: "]",
        modifier_flags: UI_KEY_MODIFIER_COMMAND | UI_KEY_MODIFIER_SHIFT,
        disable_mirroring: true,
        dom_key: "}",
        dom_code: "BracketRight",
        shift_key: true,
    },
];

/// Match a `UIKeyCommand`'s `(input, modifierFlags)` against `PRIORITY_CHORDS`,
/// ignoring non-chord bits such as Caps Lock (`UIKeyModifierAlphaShift`) and
/// numeric pad flags.
pub(crate) fn match_priority_chord(
    input: &str,
    modifier_flags: isize,
) -> Option<&'static PriorityChord> {
    let masked = modifier_flags & RELEVANT_MODIFIERS;
    PRIORITY_CHORDS
        .iter()
        .find(|chord| chord.modifier_flags == masked && input.eq_ignore_ascii_case(chord.input))
}

/// Build the JavaScript snippet that forwards a natively intercepted chord into
/// the active element (or `window`) so `key_bridge.js` remains the single owner
/// of modal guards, focus checks, and shortcut dispatch.
pub(crate) fn synthetic_keydown_js(chord: &PriorityChord) -> String {
    let key = serde_json::to_string(chord.dom_key).expect("static key string serializes");
    let code = serde_json::to_string(chord.dom_code).expect("static code string serializes");
    let shift = if chord.shift_key { "true" } else { "false" };
    format!(
        "(() => {{\
            const target = (document.activeElement && document.activeElement !== document.body)\
                ? document.activeElement : window;\
            target.dispatchEvent(new KeyboardEvent('keydown', {{\
                key: {key}, code: {code}, metaKey: true, shiftKey: {shift},\
                bubbles: true, cancelable: true, composed: true\
            }}));\
        }})();"
    )
}

#[cfg(target_os = "ios")]
pub(crate) use native::{ensure_priority_key_commands, install_main_menu_filter, stash_app};

#[cfg(target_os = "ios")]
mod native {
    use std::ffi::{c_char, c_void};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    use block2::RcBlock;
    use objc2::ffi::class_addMethod;
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
    use objc2::{class, msg_send, sel};
    use objc2_foundation::{MainThreadMarker, NSString};
    use tauri::Manager;

    use super::{match_priority_chord, synthetic_keydown_js, PRIORITY_CHORDS};

    /// `UIMenuSystemElementGroupPreferenceRemoved` from `<UIKit/UIMenuSystem.h>`.
    const UI_MENU_ELEMENT_GROUP_REMOVED: isize = 1;

    /// Darwin `RTLD_DEFAULT` (`(void *)-2`).
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

    #[link(name = "UIKit", kind = "framework")]
    unsafe extern "C" {
        static UIMenuClose: *const AnyObject;
        static UIMenuFile: *const AnyObject;
        static UIMenuFormat: *const AnyObject;
        static UIMenuFind: *const AnyObject;
        static UIMenuReplace: *const AnyObject;
        static UIMenuSpelling: *const AnyObject;
        static UIMenuSubstitutions: *const AnyObject;
        static UIMenuTransformations: *const AnyObject;
        static UIMenuSpeech: *const AnyObject;
        static UIMenuView: *const AnyObject;
    }

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    static KEYBOARD_APP: OnceLock<tauri::AppHandle> = OnceLock::new();
    static MENU_FILTER_INSTALLED: AtomicBool = AtomicBool::new(false);
    static KEY_COMMANDS_INSTALLED: AtomicBool = AtomicBool::new(false);

    /// Process-lifetime `NSArray<UIKeyCommand *>` initialized and accessed only
    /// on UIKit's main thread.
    struct MainKeyCommands(NonNull<AnyObject>);

    // SAFETY: created and dereferenced strictly on UIKit's main thread.
    unsafe impl Send for MainKeyCommands {}
    unsafe impl Sync for MainKeyCommands {}

    static PRIORITY_KEY_COMMANDS: OnceLock<MainKeyCommands> = OnceLock::new();

    pub(crate) fn stash_app(app: &tauri::AppHandle) {
        let _ = KEYBOARD_APP.set(app.clone());
    }

    /// Strip system menus that collide with Chan's hardware keyboard chords
    /// while leaving standard edit (`Cmd+C/V/X/A`) and undo/redo (`Cmd+Z`)
    /// intact. Safe to call from `UIMenuSystem.mainSystem` build callbacks.
    unsafe fn strip_conflicting_menus(builder: *mut AnyObject) {
        if builder.is_null() {
            return;
        }
        let ids: [*const AnyObject; 10] = [
            UIMenuClose,
            UIMenuFile,
            UIMenuFormat,
            UIMenuFind,
            UIMenuReplace,
            UIMenuSpelling,
            UIMenuSubstitutions,
            UIMenuTransformations,
            UIMenuSpeech,
            UIMenuView,
        ];
        for id in ids {
            if !id.is_null() {
                let _: () = msg_send![builder, removeMenuForIdentifier: id];
            }
        }
        // `UIMenuFindPanel` was introduced in iOS 26; resolve weakly so iOS 17..25
        // stays binary-compatible.
        let find_panel_sym = dlsym(RTLD_DEFAULT, c"UIMenuFindPanel".as_ptr());
        if !find_panel_sym.is_null() {
            let find_panel_id = *(find_panel_sym.cast::<*const AnyObject>());
            if !find_panel_id.is_null() {
                let _: () = msg_send![builder, removeMenuForIdentifier: find_panel_id];
            }
        }
    }

    extern "C-unwind" fn app_delegate_build_menu(
        this: &AnyObject,
        _cmd: Sel,
        builder: *mut AnyObject,
    ) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let _: () = msg_send![super(this, class!(UIResponder)), buildMenuWithBuilder: builder];
            if builder.is_null() {
                return;
            }
            let system: *mut AnyObject = msg_send![builder, system];
            let main_system: *mut AnyObject = msg_send![class!(UIMenuSystem), mainSystem];
            if !system.is_null() && system == main_system {
                strip_conflicting_menus(builder);
            }
        }));
    }

    /// Install the main menu filter on `AppDelegate` (`buildMenuWithBuilder:`)
    /// and, on iOS 26+, configure `UIMainMenuSystem.sharedSystem` so conflicting
    /// default menus (`File`/`Close`, `Format`, `Find`, `View`) are stripped.
    pub(crate) fn install_main_menu_filter() {
        if MainThreadMarker::new().is_none() {
            tracing::warn!("iOS main menu filter skipped off the main thread");
            return;
        }
        if MENU_FILTER_INSTALLED.swap(true, Ordering::SeqCst) {
            return;
        }
        let filter_menu = |builder: *mut AnyObject| {
            // SAFETY: UIKit supplies the menu builder for this main-thread call.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                strip_conflicting_menus(builder);
            }));
        };
        // SAFETY: runs once on UIKit's main thread after `tao` registers
        // `AppDelegate` and starts `UIApplicationMain`.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(UIApplication), sharedApplication];
            let delegate: *mut AnyObject = if app.is_null() {
                std::ptr::null_mut()
            } else {
                msg_send![app, delegate]
            };
            let delegate_cls: *mut AnyClass = if !delegate.is_null() {
                msg_send![delegate, class]
            } else {
                AnyClass::get(c"AppDelegate").map_or(std::ptr::null_mut(), |c| {
                    c as *const AnyClass as *mut AnyClass
                })
            };
            if !delegate_cls.is_null() {
                let imp: Imp = std::mem::transmute::<
                    extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject),
                    Imp,
                >(app_delegate_build_menu);
                let added = class_addMethod(
                    delegate_cls,
                    sel!(buildMenuWithBuilder:),
                    imp,
                    c"v@:@".as_ptr(),
                );
                if !added.as_bool() {
                    tracing::debug!("AppDelegate already implements buildMenuWithBuilder:");
                }
            } else {
                tracing::warn!("iOS AppDelegate class unavailable for main menu filter");
            }

            if let (Some(main_menu_cls), Some(config_cls)) = (
                AnyClass::get(c"UIMainMenuSystem"),
                AnyClass::get(c"UIMainMenuSystemConfiguration"),
            ) {
                let shared: Option<Retained<AnyObject>> = msg_send![main_menu_cls, sharedSystem];
                let allocated: Allocated<AnyObject> = msg_send![config_cls, alloc];
                let config: Option<Retained<AnyObject>> = if Allocated::as_ptr(&allocated).is_null()
                {
                    None
                } else {
                    msg_send![allocated, init]
                };
                if let (Some(shared), Some(config)) = (shared, config) {
                    let _: () =
                        msg_send![&*config, setNewScenePreference: UI_MENU_ELEMENT_GROUP_REMOVED];
                    let _: () =
                        msg_send![&*config, setDocumentPreference: UI_MENU_ELEMENT_GROUP_REMOVED];
                    let _: () =
                        msg_send![&*config, setPrintingPreference: UI_MENU_ELEMENT_GROUP_REMOVED];
                    let _: () =
                        msg_send![&*config, setFindingPreference: UI_MENU_ELEMENT_GROUP_REMOVED];
                    let _: () =
                        msg_send![&*config, setToolbarPreference: UI_MENU_ELEMENT_GROUP_REMOVED];
                    let _: () =
                        msg_send![&*config, setSidebarPreference: UI_MENU_ELEMENT_GROUP_REMOVED];
                    let _: () =
                        msg_send![&*config, setInspectorPreference: UI_MENU_ELEMENT_GROUP_REMOVED];
                    let _: () = msg_send![&*config, setTextFormattingPreference: UI_MENU_ELEMENT_GROUP_REMOVED];
                    let handler = RcBlock::new(filter_menu);
                    let _: () = msg_send![
                        &*shared,
                        setBuildConfiguration: &*config,
                        buildHandler: &*handler
                    ];
                    return;
                }
            }

            let main_system: *mut AnyObject = msg_send![class!(UIMenuSystem), mainSystem];
            if !main_system.is_null() {
                let _: () = msg_send![main_system, setNeedsRebuild];
            }
        }
    }

    unsafe fn priority_key_commands_array() -> *mut AnyObject {
        PRIORITY_KEY_COMMANDS
            .get_or_init(|| {
                let mut cmds: Vec<*const AnyObject> = Vec::with_capacity(PRIORITY_CHORDS.len());
                for chord in PRIORITY_CHORDS {
                    let input = NSString::from_str(chord.input);
                    let cmd: *mut AnyObject = msg_send![
                        class!(UIKeyCommand),
                        keyCommandWithInput: &*input,
                        modifierFlags: chord.modifier_flags,
                        action: sel!(chanHandlePriorityKeyCommand:)
                    ];
                    if !cmd.is_null() {
                        let _: () = msg_send![cmd, setWantsPriorityOverSystemBehavior: Bool::YES];
                        if chord.disable_mirroring {
                            let _: () = msg_send![cmd, setAllowsAutomaticMirroring: Bool::NO];
                        }
                        cmds.push(cmd.cast_const());
                    }
                }
                let arr_ptr: *mut AnyObject = msg_send![
                    class!(NSArray),
                    arrayWithObjects: cmds.as_ptr(),
                    count: cmds.len()
                ];
                let retained: Retained<AnyObject> =
                    Retained::retain(arr_ptr).expect("NSArray::arrayWithObjects:count: non-null");
                // Transfer the +1 into the process-lifetime static so returning
                // its raw pointer from `keyCommands` is always valid (+0).
                let raw = Retained::into_raw(retained);
                MainKeyCommands(NonNull::new(raw).expect("non-null NSArray"))
            })
            .0
            .as_ptr()
    }

    extern "C-unwind" fn vc_can_become_first_responder(_this: &AnyObject, _cmd: Sel) -> Bool {
        Bool::YES
    }

    extern "C-unwind" fn vc_key_commands(this: &AnyObject, _cmd: Sel) -> *mut AnyObject {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let super_cmds: *mut AnyObject =
                msg_send![super(this, class!(UIViewController)), keyCommands];
            // UIKit prioritizes advertised commands before it calls our handler.
            let presented: *mut AnyObject = msg_send![this, presentedViewController];
            if !presented.is_null() {
                return super_cmds;
            }
            let own = priority_key_commands_array();
            if super_cmds.is_null() {
                own
            } else {
                msg_send![super_cmds, arrayByAddingObjectsFromArray: own]
            }
        }))
        .unwrap_or(std::ptr::null_mut())
    }

    extern "C-unwind" fn vc_handle_priority_key_command(
        this: &AnyObject,
        _cmd: Sel,
        command: *mut AnyObject,
    ) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            if command.is_null() {
                return;
            }
            let presented: *mut AnyObject = msg_send![this, presentedViewController];
            if !presented.is_null() {
                return;
            }
            let input_ptr: *mut NSString = msg_send![command, input];
            if input_ptr.is_null() {
                return;
            }
            let input = (&*input_ptr).to_string();
            let flags: isize = msg_send![command, modifierFlags];
            let Some(chord) = match_priority_chord(&input, flags) else {
                return;
            };
            let Some(app) = KEYBOARD_APP.get() else {
                return;
            };
            let Some(main) = app.get_webview_window("main") else {
                return;
            };
            let js = synthetic_keydown_js(chord);
            if let Err(error) = main.eval(&js) {
                tracing::warn!(%error, input = chord.input, "forwarding iOS priority key command failed");
            }
        }));
    }

    /// Attach priority `UIKeyCommand`s to `"main"`'s root `UIViewController`
    /// class once the window exists, and ensure the main menu filter is active.
    pub(crate) fn ensure_priority_key_commands() {
        let Some(app) = KEYBOARD_APP.get() else {
            tracing::warn!("iOS priority key commands checked before app handle was stored");
            return;
        };
        let Some(main) = app.get_webview_window("main") else {
            tracing::warn!("iOS priority key commands found no main webview window");
            return;
        };
        if let Err(error) = main.with_webview(|wv| {
            install_main_menu_filter();
            if KEY_COMMANDS_INSTALLED.load(Ordering::SeqCst) {
                return;
            }
            // SAFETY: Tauri runs `with_webview` on UIKit's main thread with the
            // live view controller hosting `"main"`'s `WKWebView`.
            unsafe {
                let host_ptr = wv.view_controller().cast::<AnyObject>();
                if host_ptr.is_null() {
                    return;
                }
                let vc_cls: *mut AnyClass = msg_send![&*host_ptr, class];
                if vc_cls.is_null() {
                    return;
                }
                let can_become_imp: Imp = std::mem::transmute::<
                    extern "C-unwind" fn(&AnyObject, Sel) -> Bool,
                    Imp,
                >(vc_can_become_first_responder);
                let key_cmds_imp: Imp = std::mem::transmute::<
                    extern "C-unwind" fn(&AnyObject, Sel) -> *mut AnyObject,
                    Imp,
                >(vc_key_commands);
                let handle_imp: Imp = std::mem::transmute::<
                    extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject),
                    Imp,
                >(vc_handle_priority_key_command);
                for (selector, implementation, types) in [
                    (sel!(canBecomeFirstResponder), can_become_imp, c"B@:"),
                    (sel!(chanHandlePriorityKeyCommand:), handle_imp, c"v@:@"),
                    (sel!(keyCommands), key_cmds_imp, c"@@:"),
                ] {
                    if !class_addMethod(vc_cls, selector, implementation, types.as_ptr()).as_bool()
                    {
                        tracing::warn!(%selector, "adding iOS priority key command method failed");
                    }
                }

                KEY_COMMANDS_INSTALLED.store(true, Ordering::SeqCst);
            }
        }) {
            tracing::warn!(%error, "scheduling iOS priority key commands on main webview failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_cmd_w_and_ignores_caps_lock_and_case() {
        let chord = match_priority_chord("w", UI_KEY_MODIFIER_COMMAND).expect("Cmd+W matches");
        assert_eq!(chord.dom_code, "KeyW");
        assert!(!chord.shift_key);

        let caps_lock = 1 << 16;
        let with_caps = match_priority_chord("W", UI_KEY_MODIFIER_COMMAND | caps_lock)
            .expect("CapsLock ignored");
        assert_eq!(with_caps.dom_code, "KeyW");

        assert!(
            match_priority_chord("w", UI_KEY_MODIFIER_COMMAND | UI_KEY_MODIFIER_SHIFT).is_none()
        );
        assert!(match_priority_chord("w", UI_KEY_MODIFIER_CONTROL).is_none());
    }

    #[test]
    fn claims_cmd_p_for_computers_without_control_or_shift() {
        let chord = match_priority_chord("p", UI_KEY_MODIFIER_COMMAND).expect("Cmd+P matches");
        assert_eq!(PRIORITY_CHORDS.iter().filter(|c| c.input == "p").count(), 1);
        assert!(!chord.disable_mirroring);
        assert!(match_priority_chord("p", UI_KEY_MODIFIER_CONTROL).is_none());
        for extra in [UI_KEY_MODIFIER_CONTROL, UI_KEY_MODIFIER_SHIFT] {
            assert!(match_priority_chord("p", UI_KEY_MODIFIER_COMMAND | extra).is_none());
        }
    }

    #[test]
    fn matches_cmd_shift_brackets_with_mirroring_disabled() {
        let prev = match_priority_chord("[", UI_KEY_MODIFIER_COMMAND | UI_KEY_MODIFIER_SHIFT)
            .expect("Cmd+Shift+[ matches");
        assert_eq!(prev.dom_key, "{");
        assert_eq!(prev.dom_code, "BracketLeft");
        assert!(prev.shift_key);
        assert!(prev.disable_mirroring);

        let next = match_priority_chord("]", UI_KEY_MODIFIER_COMMAND | UI_KEY_MODIFIER_SHIFT)
            .expect("Cmd+Shift+] matches");
        assert_eq!(next.dom_key, "}");
        assert_eq!(next.dom_code, "BracketRight");
        assert!(next.shift_key);
        assert!(next.disable_mirroring);

        assert!(match_priority_chord("[", UI_KEY_MODIFIER_COMMAND).is_none());
        assert!(match_priority_chord("]", UI_KEY_MODIFIER_COMMAND).is_none());
    }

    #[test]
    fn synthetic_keydown_js_dispatches_expected_fields() {
        for (key, code) in [("w", "KeyW"), ("p", "KeyP")] {
            let chord = match_priority_chord(key, UI_KEY_MODIFIER_COMMAND).unwrap();
            let js = synthetic_keydown_js(chord);
            assert!(js.contains("new KeyboardEvent('keydown'"));
            assert!(js.contains(&format!("key: \"{key}\"")));
            assert!(js.contains(&format!("code: \"{code}\"")));
            assert!(js.contains("metaKey: true"));
            assert!(js.contains("shiftKey: false"));
        }

        let cmd_shift_prev =
            match_priority_chord("[", UI_KEY_MODIFIER_COMMAND | UI_KEY_MODIFIER_SHIFT).unwrap();
        let js_prev = synthetic_keydown_js(cmd_shift_prev);
        assert!(js_prev.contains("key: \"{\""));
        assert!(js_prev.contains("code: \"BracketLeft\""));
        assert!(js_prev.contains("shiftKey: true"));
    }
}
