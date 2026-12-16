//! Runtime-minted IPC grants for authenticated gateway devserver windows.
//!
//! A grant is minted only after the gateway entry endpoint authorizes one
//! explicit roster target. Its `remote.urls` contains that response's validated
//! canonical exact origin, never a discovery-apex wildcard. Official and
//! self-hosted gateways use the same path.
//!
//! Rules the mint must never break, each pinned by a test below:
//!
//! - NO scoped permissions: runtime scope ids collide with build-time ids.
//! - NO deny entries: deny entries are ORIGIN-BLIND in tauri's
//!   `resolve_access` (the origin-match result of a denied command is
//!   discarded), so any deny entry would kill the command on EVERY origin.
//! - Once per exact origin and process: re-adding a capability ACCUMULATES duplicate
//!   resolved-command entries (no dedup on the identifier); duplicates are
//!   harmless to resolution but grow the authority without bound. There is
//!   no remove_capability: a removed gateway's grant persists until the
//!   app restarts. Revocation therefore closes managed windows immediately but
//!   a hard ACL purge requires quitting Chan Desktop.
//! - The minted JSON must parse and every permission must resolve:
//!   `add_capability`'s string form PANICS on malformed JSON
//!   (`RuntimeCapability::build` expect) and on permissions missing from
//!   the build-time ACL manifests (`Resolved::resolve` unwrap), aborting
//!   the app. [`mint_exact_origin_grant`] parses as a guard before handing the
//!   string over, and the pins keep the resolution path green.
//!
//! The tests drive the production `on_message` dispatch through the mock
//! runtime against the app's real generated ACL context: IPC access is
//! resolved against the shared `RuntimeAuthority` on every invoke, never
//! snapshotted per window, so a `lib-*` window that is ALREADY OPEN when
//! the capability is added gains the grant on its next invoke. What unit
//! tests cannot prove on a headless host - a real OS webview delivering an
//! invoke from a remote https page - is covered by the desktop hand-smoke;
//! native-shell smoke covers the real WebView delivery path.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use tauri::utils::acl::capability::CapabilityFile;
use tauri::utils::acl::RemoteUrlPattern;
use tauri::Manager;

/// Canonicalize and validate the one exact origin a runtime capability may
/// carry: scheme, host and port only, and a host of letters, digits, `.`,
/// `-` and `_`, or an IP literal, so it holds no URL pattern syntax but an
/// IPv6 literal's colons, which [`exact_origin_remote_urls`] escapes.
fn canonical_exact_origin(exact_origin: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(exact_origin).map_err(|e| format!("invalid exact origin: {e}"))?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return Err(format!("exact origin {exact_origin:?} must be http(s)"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("exact origin {exact_origin:?} has no host"))?;
    if host.contains('*')
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(format!(
            "exact origin {exact_origin:?} must contain only scheme, host, and port"
        ));
    }
    let plain_host = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
        Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)) => true,
        None => false,
    };
    if !plain_host {
        return Err(format!(
            "exact origin {exact_origin:?} has a host with characters other than letters, digits, '.', '-' and '_'"
        ));
    }
    url::Url::parse(&parsed.origin().ascii_serialization())
        .map_err(|e| format!("invalid exact origin: {e}"))
}

/// The remote URL Tauri matches pages against for one exact origin. An IPv6
/// literal's colons are escaped: a bare colon starts a named group in Tauri's
/// URL pattern syntax, which fails to parse or matches more than the origin.
pub fn exact_origin_remote_urls(exact_origin: &str) -> Result<Vec<String>, String> {
    let origin = canonical_exact_origin(exact_origin)?;
    let host = origin.host_str().expect("canonical origin has a host");
    let host = match origin.host() {
        Some(url::Host::Ipv6(_)) => host.replace(':', "\\:"),
        _ => host.to_owned(),
    };
    let port = origin.port().map(|p| format!(":{p}")).unwrap_or_default();
    let remote_url = format!("{}://{host}{port}", origin.scheme());
    let pattern: RemoteUrlPattern = remote_url
        .parse()
        .map_err(|e| format!("exact origin {remote_url:?} is not a URL pattern: {e:?}"))?;
    if !pattern.test(&origin) {
        return Err(format!(
            "URL pattern {remote_url:?} does not match its own origin"
        ));
    }
    Ok(vec![remote_url])
}

/// Every app command the minted gateway grant carries, in the module that
/// owns the grant so the advertisement cannot drift from the authority: the
/// ACL parity tests in serve.rs assert this list equals the grant recomputed
/// from the capability sources. It is what a gateway-served `lib-*` window on
/// a minted exact origin may invoke; a loopback window's effective grant
/// differs at the edges (it lacks `gateway_csrf_token`; it holds `probe_url`,
/// which `capabilities/workspace.json` grants to local app pages and to the
/// `http://127.0.0.1:*` and `http://localhost:*` origins it lists, in
/// `control-terminal-*`, `terminal-exec`, `local::*` and `lib-*` windows,
/// while this set
/// withholds it; and it holds `read_dropped_paths` only where local-drop
/// applies), which cannot mislead because a locally served page never skews
/// from its host.
///
/// `native_vocabulary` is itself a member: an app old enough to lack an
/// advertised command is also old enough to lack this query, so a page that
/// cannot ask falls back to interpreting the refusal, and a page that can
/// ask may trust absence from this list as a version statement.
pub const GATEWAY_WINDOW_COMMANDS: &[&str] = &[
    "abandon_devserver_for_window",
    "answer_window_close",
    "append_generated_download",
    "begin_generated_download",
    "cancel_generated_download",
    "cancel_native_transfer",
    "close_preflight_ack",
    "close_preflight_finalized",
    "close_preflight_register",
    "close_preflight_report",
    "close_window_refusal",
    "create_library_window",
    "download_file_native",
    "dropped_files",
    "finish_generated_download",
    "focus_library_window",
    "gateway_csrf_token",
    "hide_window_from_close_confirm",
    "native_terminal_state",
    "native_transfer_status",
    "native_vocabulary",
    "open_devtools",
    "open_external_url",
    "open_new_window",
    "open_reverse_tunnel",
    "platform_os",
    "prepare_window_close",
    "privacy_settings",
    "read_clipboard_html",
    "read_clipboard_image",
    "read_clipboard_text",
    "read_dropped_file",
    "read_primary_selection",
    "reconnect_devserver_for_window",
    "reload_window",
    "request_app_quit",
    "request_close_window",
    "request_tmux_detach",
    "set_launcher_focus_color",
    "set_privacy_settings",
    "set_terminal_background_opacity",
    "set_titlebar_tabs",
    "set_titlebar_tabs_preference",
    "show_computers_for_window",
    "terminal_background_opacity",
    "titlebar_chrome",
    "titlebar_menu_popup",
    "titlebar_tabs_preference",
    "titlebar_window_control",
    "toggle_launcher_panel",
    "upload_files_native",
    "write_clipboard_html",
    "write_clipboard_image",
    "write_clipboard_text",
    "write_primary_selection",
    "zoom_in",
    "zoom_out",
    "zoom_reset",
];

/// The capability JSON minted for one authenticated exact origin: the
/// gateway-window permission set, native transfer permissions, the event
/// listen pair (a page follows the desktop's terminal background opacity
/// through an event), fullscreen, window dragging and the maximize toggle
/// (the drag space of a tab bar in the title bar), and webview zoom,
/// `lib-*` windows only, and one `remote.urls` entry. The gateway-window set is
/// workspace-window without `allow-probe-url`, because the connecting screen
/// is a local app page and a remote gateway origin must not receive the
/// reachability oracle.
/// No scoped permissions, no deny entries (see the module doc for why
/// both rules are absolute).
pub fn exact_origin_capability_json(exact_origin: &str) -> Result<String, String> {
    let remote_urls = exact_origin_remote_urls(exact_origin)?;
    Ok(serde_json::json!({
        "identifier": "gateway-window",
        "description": "authenticated exact-origin grant for a gateway-served lib window",
        "remote": { "urls": remote_urls },
        "windows": ["lib-*"],
        "permissions": [
            "gateway-window",
            "allow-gateway-csrf-token",
            "allow-download-file-native",
            "allow-upload-files-native",
            "allow-native-transfer-status",
            "allow-cancel-native-transfer",
            "allow-begin-generated-download",
            "allow-append-generated-download",
            "allow-finish-generated-download",
            "allow-cancel-generated-download",
            "allow-read-dropped-file",
            "core:event:allow-listen",
            "core:event:allow-unlisten",
            "core:webview:allow-set-webview-zoom",
            "core:window:allow-set-fullscreen",
            "core:window:allow-start-dragging",
            "core:window:allow-internal-toggle-maximize",
        ],
    })
    .to_string())
}

fn minted_origins() -> &'static Mutex<HashSet<String>> {
    static MINTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    MINTED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Grant `lib-*` windows on `exact_origin` their native IPC vocabulary once per
/// process. Already-open windows on the origin gain the grant on their next
/// invoke; revocation prevents managed reopening but cannot remove this Tauri
/// authority entry until process exit.
pub fn mint_exact_origin_grant<R: tauri::Runtime>(
    manager: &impl Manager<R>,
    exact_origin: &str,
) -> Result<bool, String> {
    let origin = canonical_exact_origin(exact_origin)?
        .origin()
        .ascii_serialization();
    // Poison-tolerant: an unwind inside add_capability (its panic paths
    // are pinned unreachable for our JSON, but pins are not proofs) must
    // not wedge every later mint into a panic on this lock; recovering a
    // possibly-stale set risks at most one duplicate re-mint, which
    // resolution tolerates.
    let mut minted = minted_origins().lock().unwrap_or_else(|e| e.into_inner());
    if minted.contains(&origin) {
        tracing::debug!(
            exact_origin = %origin,
            "gateway-window capability already minted for this origin"
        );
        return Ok(false);
    }
    let json = exact_origin_capability_json(&origin)?;
    // Parse first: the string form of add_capability ABORTS on malformed
    // JSON, so guard with the fallible parse before handing the string
    // over (the unresolvable-permission abort stays covered by the pins).
    json.parse::<CapabilityFile>()
        .map_err(|e| format!("minted capability does not parse: {e}"))?;
    manager
        .add_capability(json)
        .map_err(|e| format!("adding gateway capability: {e}"))?;
    // The ACL refuses gateway_csrf_token before any handler runs, so no
    // desktop-side code sees a refusal and nothing else records which origin
    // actually carries the grant. Pair this line with the SPA's refusal log
    // (origin + window label) to tell an origin that was never minted from one
    // minted for a different origin than the window presents.
    tracing::info!(
        exact_origin = %origin,
        "minted the gateway-window capability for lib-* windows on this origin"
    );
    minted.insert(origin);
    Ok(true)
}

/// Test-only read on the process-global mint set: roster-side tests prove
/// a parsed roster origin never reaches the mint (the entry flow is the
/// only mint path).
#[cfg(test)]
pub(crate) fn is_minted(exact_origin: &str) -> bool {
    minted_origins()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(exact_origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::panic::{catch_unwind, AssertUnwindSafe};

    use tauri::ipc::{CallbackFn, InvokeBody};
    use tauri::test::{get_ipc_response, mock_builder, INVOKE_KEY};
    use tauri::webview::InvokeRequest;
    use tauri::{WebviewUrl, WebviewWindowBuilder};

    /// Stub for the `platform_os` app command (granted to `lib-*` windows
    /// via the `gateway-window` permission set), so an allowed invoke
    /// has a handler to reach and returns a recognizable body.
    #[tauri::command]
    fn platform_os() -> &'static str {
        "stub-os"
    }

    /// Stub for the `open_reverse_tunnel` app command (also granted through
    /// the `gateway-window` set): the `cs tunnel` trigger must reach
    /// devserver-served `lib-*` windows, so the scope test pins the minted
    /// grant carrying it.
    #[tauri::command]
    fn open_reverse_tunnel() -> &'static str {
        "stub-tunnel"
    }

    /// Stub for the gateway-only CSRF mirror command. Unlike the broader
    /// gateway-window set, its permission is carried directly by the minted
    /// exact-origin capability.
    #[tauri::command]
    fn gateway_csrf_token() -> &'static str {
        "stub-csrf"
    }

    /// Stubs for the command deck's library-window commands. Their permissions
    /// sit in the `gateway-window` SET rather than in this capability's own
    /// permission list, so these pins are what prove a gateway-served `lib-*`
    /// window really reaches them through the set the minted capability carries.
    #[tauri::command]
    fn create_library_window() -> &'static str {
        "stub-create"
    }

    #[tauri::command]
    fn focus_library_window() -> &'static str {
        "stub-focus"
    }

    #[tauri::command]
    fn read_primary_selection() -> &'static str {
        "stub-primary"
    }

    #[tauri::command]
    fn write_primary_selection() -> &'static str {
        "stub-primary-write"
    }

    /// Stub for the disconnect overlay's Show in Computers, granted to
    /// `lib-*` windows through both window sets.
    #[tauri::command]
    fn show_computers_for_window() -> &'static str {
        "stub-computers"
    }

    #[tauri::command]
    fn close_preflight_register() -> &'static str {
        "stub-preflight-register"
    }

    #[tauri::command]
    fn close_preflight_ack() -> &'static str {
        "stub-preflight-ack"
    }

    #[tauri::command]
    fn close_preflight_report() -> &'static str {
        "stub-preflight-report"
    }

    #[tauri::command]
    fn close_preflight_finalized() -> &'static str {
        "stub-preflight-finalized"
    }

    #[tauri::command]
    fn request_tmux_detach() -> &'static str {
        "stub-tmux-detach"
    }

    /// Stub for `read_dropped_paths` - the one command a loopback
    /// workspace window holds that `lib-*` windows never get, on any
    /// origin. Registered so the out-of-set denial pin cannot pass
    /// vacuously: if a capability ever leaked this command to lib
    /// windows, the invoke would reach this handler and return Ok,
    /// failing the pin (an unregistered command is rejected with the same
    /// Err shape as an ACL denial).
    #[tauri::command]
    fn read_dropped_paths() -> &'static str {
        "leaked"
    }

    /// A mock-runtime app built from the REAL generated context: the
    /// actual ACL manifests and static capabilities of chan-desktop, no
    /// display server required.
    fn mock_desktop_app() -> tauri::App<tauri::test::MockRuntime> {
        mock_builder()
            .invoke_handler(tauri::generate_handler![
                platform_os,
                gateway_csrf_token,
                read_dropped_paths,
                open_reverse_tunnel,
                create_library_window,
                focus_library_window,
                read_primary_selection,
                write_primary_selection,
                show_computers_for_window,
                close_preflight_register,
                close_preflight_ack,
                close_preflight_report,
                close_preflight_finalized,
                request_tmux_detach
            ])
            .build(crate::app_context())
            .expect("mock app builds from the real context")
    }

    fn lib_window(
        app: &tauri::App<tauri::test::MockRuntime>,
        label: &str,
        url: &str,
    ) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
        // A webview's build creates its data directory, by default the app's
        // own under the user's home. The mock runtime never opens it, so a
        // directory that lives only through the build is enough.
        let data = tempfile::tempdir().expect("webview data directory");
        WebviewWindowBuilder::new(app, label, WebviewUrl::External(url.parse().unwrap()))
            .data_directory(data.path().to_path_buf())
            .build()
            .expect("mock webview window")
    }

    /// Drives `Webview::on_message` with `cmd` as if a page at `url` sent
    /// it: the same per-invoke path (origin derivation + live authority
    /// lookup) production IPC takes.
    fn invoke_from(
        webview: &tauri::WebviewWindow<tauri::test::MockRuntime>,
        url: &str,
        cmd: &str,
    ) -> Result<String, serde_json::Value> {
        get_ipc_response(
            webview,
            InvokeRequest {
                cmd: cmd.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: url.parse().unwrap(),
                body: InvokeBody::default(),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|body| body.deserialize::<String>().expect("string response"))
    }

    const EXACT_ORIGIN: &str = "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app";
    const GATEWAY_PAGE: &str = "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/";
    /// The label the window watcher actually builds: `native_label` is
    /// `{library_id}::{window_id}`, never a flat `lib-x`.
    const WATCHED_LABEL: &str = "lib-0a1b2c3d4e5f::w-7";
    /// The page a watched gateway window actually loads: `gateway_url` joins
    /// the pinned proxy origin to `window_entry_path`, so the document sits
    /// under a tenant prefix, never at the origin root.
    const WATCHED_PAGE: &str =
        "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/api/notes-1a2b3c/index.html";
    const SIBLING_PAGE: &str = "https://bob--1a2b3c4d5e6f.p1.proxy.chan.app/";
    const PROXY_APEX_PAGE: &str = "https://p1.proxy.chan.app/";
    const WRONG_PORT_PAGE: &str = "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app:444/";
    const OTHER_REMOTE_PAGE: &str = "https://ws1.unrelated.example/";

    fn production_json() -> String {
        exact_origin_capability_json(EXACT_ORIGIN).unwrap()
    }

    #[test]
    fn remote_urls_are_one_canonical_exact_origin() {
        assert_eq!(
            exact_origin_remote_urls(EXACT_ORIGIN).unwrap(),
            vec![EXACT_ORIGIN.to_string()]
        );
        assert_eq!(
            exact_origin_remote_urls("https://alice--0a1b2c3d4e5f.p1.proxy.chan.app:443").unwrap(),
            vec![EXACT_ORIGIN.to_string()],
            "effective default ports canonicalize"
        );
        for invalid in [
            "ftp://x",
            "not a url",
            "https://*.p1.proxy.chan.app",
            "https://user@alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/path",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/?q=1",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/#fragment",
        ] {
            assert!(exact_origin_remote_urls(invalid).is_err(), "{invalid}");
        }
    }

    /// The core pin: a foreign-origin invoke is denied before the mint,
    /// the SAME already-open window is allowed right after it, and a
    /// window created after the mint is covered too. Consumes the
    /// PRODUCTION mint path end to end. This test is the sole
    /// mint_exact_origin_grant caller for EXACT_ORIGIN: the once-guard
    /// is process-global, so a second caller would read Ok(false)
    /// depending on test order.
    #[test]
    fn runtime_grant_reaches_already_open_and_later_windows() {
        let app = mock_desktop_app();

        let open_before_mint = lib_window(&app, "lib-before", GATEWAY_PAGE);
        assert!(
            invoke_from(&open_before_mint, GATEWAY_PAGE, "platform_os").is_err(),
            "foreign origin must be denied before the mint"
        );

        assert_eq!(
            mint_exact_origin_grant(&app, EXACT_ORIGIN),
            Ok(true),
            "first mint for the origin installs the capability"
        );

        assert_eq!(
            invoke_from(&open_before_mint, GATEWAY_PAGE, "platform_os"),
            Ok("stub-os".into()),
            "an already-open window gains the grant on its next invoke"
        );
        assert_eq!(
            invoke_from(&open_before_mint, GATEWAY_PAGE, "gateway_csrf_token"),
            Ok("stub-csrf".into()),
            "the gateway-only token command rides the minted exact-origin grant"
        );

        let opened_after_mint = lib_window(&app, "lib-after", GATEWAY_PAGE);
        assert_eq!(
            invoke_from(&opened_after_mint, GATEWAY_PAGE, "platform_os"),
            Ok("stub-os".into()),
            "windows created after the mint are covered"
        );

        // The once-per-(origin, run) guard: a reconnect does not
        // accumulate duplicate grants.
        assert_eq!(mint_exact_origin_grant(&app, EXACT_ORIGIN), Ok(false));
    }

    /// The grant must not leak: wrong origin, wrong window label, or a
    /// command outside the granted set all stay denied after the mint.
    #[test]
    fn runtime_grant_stays_scoped() {
        let app = mock_desktop_app();
        app.add_capability(production_json())
            .expect("add_capability returned Ok");

        let lib = lib_window(&app, "lib-scoped", GATEWAY_PAGE);
        for denied in [
            SIBLING_PAGE,
            PROXY_APEX_PAGE,
            WRONG_PORT_PAGE,
            OTHER_REMOTE_PAGE,
        ] {
            assert!(
                invoke_from(&lib, denied, "platform_os").is_err(),
                "origin {denied} must stay outside the exact grant"
            );
            assert!(
                invoke_from(&lib, denied, "gateway_csrf_token").is_err(),
                "origin {denied} must not read the gateway CSRF token"
            );
            for command in ["create_library_window", "focus_library_window"] {
                assert!(
                    invoke_from(&lib, denied, command).is_err(),
                    "origin {denied} must not open or raise a native library window"
                );
            }
        }
        assert!(
            invoke_from(&lib, GATEWAY_PAGE, "read_dropped_paths").is_err(),
            "commands outside the granted set stay denied"
        );
        assert_eq!(
            invoke_from(&lib, GATEWAY_PAGE, "open_reverse_tunnel"),
            Ok("stub-tunnel".into()),
            "the cs tunnel trigger is part of the minted lib-window vocabulary"
        );
        assert_eq!(
            invoke_from(&lib, GATEWAY_PAGE, "create_library_window"),
            Ok("stub-create".into()),
            "a gateway lib window mints its own library's windows natively"
        );
        assert_eq!(
            invoke_from(&lib, GATEWAY_PAGE, "focus_library_window"),
            Ok("stub-focus".into()),
            "a gateway lib window raises its own library's windows natively"
        );

        let non_lib = lib_window(&app, "settings-scoped", GATEWAY_PAGE);
        assert!(
            invoke_from(&non_lib, GATEWAY_PAGE, "platform_os").is_err(),
            "window labels outside lib-* stay denied"
        );
        assert!(
            invoke_from(&non_lib, GATEWAY_PAGE, "gateway_csrf_token").is_err(),
            "window labels outside lib-* cannot read the gateway CSRF token"
        );
    }

    #[test]
    fn primary_selection_commands_follow_clipboard_authority() {
        let app = mock_desktop_app();
        app.add_capability(production_json()).unwrap();
        let gateway = lib_window(&app, WATCHED_LABEL, WATCHED_PAGE);
        let local = lib_window(&app, "local::primary", "http://127.0.0.1:12345/");
        for (cmd, reply) in [
            ("read_primary_selection", "stub-primary"),
            ("write_primary_selection", "stub-primary-write"),
        ] {
            assert_eq!(invoke_from(&gateway, WATCHED_PAGE, cmd), Ok(reply.into()));
            assert_eq!(
                invoke_from(&local, "http://127.0.0.1:12345/", cmd),
                Ok(reply.into())
            );
            assert!(invoke_from(&gateway, SIBLING_PAGE, cmd).is_err());
        }
    }

    /// The reconnecting cover's Show in Computers reaches the desktop from a
    /// gateway-served devserver window through the minted grant, at the label
    /// and page the watcher builds, and from a loopback devserver window
    /// through the workspace capability; another tenant's page stays out.
    #[test]
    fn show_in_computers_reaches_every_devserver_window() {
        let app = mock_desktop_app();
        let watched = lib_window(&app, WATCHED_LABEL, WATCHED_PAGE);
        assert!(
            invoke_from(&watched, WATCHED_PAGE, "show_computers_for_window").is_err(),
            "a gateway origin is denied before its grant is minted"
        );
        app.add_capability(production_json())
            .expect("add_capability returned Ok");
        assert_eq!(
            invoke_from(&watched, WATCHED_PAGE, "show_computers_for_window"),
            Ok("stub-computers".into())
        );
        assert!(invoke_from(&watched, SIBLING_PAGE, "show_computers_for_window").is_err());
        let loopback = lib_window(&app, "lib-0a1b::w-2", "http://127.0.0.1:4090/");
        assert_eq!(
            invoke_from(
                &loopback,
                "http://127.0.0.1:4090/",
                "show_computers_for_window"
            ),
            Ok("stub-computers".into())
        );
    }

    /// The shapes production presents, which no other pin here uses: every
    /// window above is labelled flat (`lib-scoped`) and every page is the
    /// origin root, while a watcher-opened gateway window is
    /// `{library_id}::{window_id}` on a tenant path. A grant that resolved
    /// only for a flat label, or only at `/`, would pass every other pin in
    /// this module and still refuse the window an owner actually gets.
    #[test]
    fn runtime_grant_covers_the_label_and_page_the_watcher_builds() {
        let app = mock_desktop_app();
        app.add_capability(production_json())
            .expect("add_capability returned Ok");

        let watched = lib_window(&app, WATCHED_LABEL, WATCHED_PAGE);
        assert_eq!(
            invoke_from(&watched, WATCHED_PAGE, "create_library_window"),
            Ok("stub-create".into()),
            "the command deck's mint must resolve for the real label and tenant path"
        );
        assert_eq!(
            invoke_from(&watched, WATCHED_PAGE, "focus_library_window"),
            Ok("stub-focus".into()),
            "raising a sibling window must resolve for the real label and tenant path"
        );
        assert_eq!(
            invoke_from(&watched, WATCHED_PAGE, "gateway_csrf_token"),
            Ok("stub-csrf".into()),
            "the CSRF mirror must resolve for the real label and tenant path"
        );

        // Non-vacuity: the scoping still holds at these shapes, so a pass
        // above cannot come from a grant that stopped discriminating.
        assert!(
            invoke_from(&watched, SIBLING_PAGE, "create_library_window").is_err(),
            "another tenant's page must stay outside the grant"
        );
        assert!(
            invoke_from(&watched, WATCHED_PAGE, "read_dropped_paths").is_err(),
            "commands outside the granted set stay denied at these shapes"
        );
        let foreign = lib_window(&app, "foreign-3", WATCHED_PAGE);
        assert!(
            invoke_from(&foreign, WATCHED_PAGE, "create_library_window").is_err(),
            "an unregistered lib-* label on the same origin is not a library window"
        );
    }

    /// The ordering the grant depends on and nothing else enforces. A
    /// `lib-*` window reaches its native vocabulary only if the capability
    /// for its origin was already added, and the ACL refuses before any
    /// desktop code runs, so a mint that moved after the window could open
    /// would surface as an unexplained per-command refusal on the page with
    /// nothing logged on this side. Pinned against the source because the
    /// invariant is the ORDER of three statements, which no unit test on the
    /// mint itself can observe.
    #[test]
    fn the_rostered_connect_mints_before_a_window_can_exist() {
        const MAIN_RS: &str = include_str!("main.rs");
        // Both needles are the DEFINITION form, at line start with its open
        // paren, and both must be proven present. The bare name also appears
        // in string literals in this file's own tests, so a looser needle
        // bounds the slice on a test rather than on the function, and a
        // `split(..).next()` end would widen it to the rest of the file: under
        // either, the mint could be found somewhere else entirely while the
        // rostered connect had lost it, and this pin would still pass.
        let after = MAIN_RS
            .split("\nasync fn connect_rostered_devserver(")
            .nth(1)
            .expect("connect_rostered_devserver is defined");
        let end = after
            .find("\nasync fn connect_devserver_impl_inner(")
            .expect("the rostered connect precedes the raw inner, which bounds this slice");
        let connect = &after[..end];

        let mint = connect
            .find("mint_exact_origin_grant")
            .expect("the rostered connect mints the exact-origin grant");
        let install = connect
            .find("install_gateway_webview_session")
            .expect("the rostered connect installs the WebView session");
        let prepare = connect
            .find("prepare_devserver_window_watcher")
            .expect("the rostered connect prepares the window watcher");
        let wire = connect
            .find("wire_devserver_watcher")
            .expect("the rostered connect wires the window watcher");
        assert!(
            mint < install && mint < prepare && prepare < wire,
            "the grant must be in place before any window can be built on the origin"
        );

        let statement = &connect[mint..][..connect[mint..]
            .find(';')
            .expect("the mint is a single statement")];
        assert!(
            statement.contains("proxy_origin"),
            "the mint must use the connection's pinned origin, the same value navigation builds from"
        );
        assert!(
            statement.contains('?'),
            "a failed mint must abort the connect rather than leave an ungranted window"
        );
    }

    /// Both add_capability panic paths, pinned unreachable for the JSON
    /// the mint produces: it parses as a CapabilityFile and every named
    /// permission resolves against the app's build-time manifests.
    #[test]
    fn minted_capability_parses_and_resolves() {
        let json = production_json();
        json.parse::<CapabilityFile>()
            .expect("minted JSON parses as a capability");

        // A clean return proves resolution: an unresolvable set panics
        // inside add_capability before an Err is ever reachable.
        let app = mock_desktop_app();
        app.add_capability(json)
            .expect("add_capability returned Ok");
    }

    /// The minted exact-origin grant must not carry the reachability oracle.
    /// probe_url exists for the bundled local connecting screen, its only
    /// caller; `capabilities/workspace.json` hands it to
    /// `control-terminal-*`, `terminal-exec`, `local::*` and `lib-*` windows
    /// on a local app
    /// page or on one of the two origins that file lists, and a
    /// gateway-served page receives the gateway-window set, which excludes
    /// it.
    #[test]
    fn minted_capability_does_not_grant_probe_url() {
        let json = production_json();
        let cap: serde_json::Value = serde_json::from_str(&json).expect("minted JSON parses");
        let perms: Vec<String> = cap["permissions"]
            .as_array()
            .expect("permissions is an array")
            .iter()
            .map(|p| p.as_str().expect("permission is a string").to_string())
            .collect();
        assert!(
            perms.iter().all(|p| p != "workspace-window" && p != "allow-probe-url"),
            "minted gateway capability must not carry workspace-window or allow-probe-url: {perms:?}",
        );
        assert!(
            perms.iter().any(|p| p == "gateway-window"),
            "minted gateway capability must carry the gateway-window set: {perms:?}",
        );
    }

    /// Re-adding the same capability accumulates duplicate grants rather
    /// than erroring or replacing: resolution still allows the command,
    /// which is why mint_exact_origin_grant keeps its once-per-origin guard
    /// guard rather than re-issuing on every connect.
    #[test]
    fn re_minting_accumulates_without_breaking_resolution() {
        let app = mock_desktop_app();
        let json = production_json();
        app.add_capability(json.clone())
            .expect("add_capability returned Ok");
        app.add_capability(json).expect("re-add returned Ok");
        let webview = lib_window(&app, "lib-remint", GATEWAY_PAGE);
        assert_eq!(
            invoke_from(&webview, GATEWAY_PAGE, "platform_os"),
            Ok("stub-os".into())
        );
    }

    /// The hazard the pins above guard: malformed JSON and unknown
    /// permissions don't error, they PANIC (and abort the app outside
    /// catch_unwind). Documents why the minted shape must stay pinned.
    #[test]
    fn malformed_or_unresolvable_capability_panics() {
        let app = mock_desktop_app();
        assert!(
            catch_unwind(AssertUnwindSafe(|| app.add_capability("{not json"))).is_err(),
            "malformed JSON panics"
        );
        drop(app);

        let app = mock_desktop_app();
        let unresolvable = serde_json::json!({
            "identifier": "gateway-window-bad",
            "description": "",
            "remote": { "urls": ["https://*.proxy.gw-test.example"] },
            "windows": ["lib-*"],
            "permissions": ["no-such-permission"],
        })
        .to_string();
        assert!(
            catch_unwind(AssertUnwindSafe(|| app.add_capability(unresolvable))).is_err(),
            "unknown permission panics"
        );
    }

    /// Hosts carrying URL pattern metacharacters or other non-hostname
    /// punctuation are refused before reaching Tauri's remote URL pattern
    /// parser, so a crafted origin cannot widen a grant or panic
    /// `add_capability`.
    #[test]
    fn hosts_carrying_url_pattern_syntax_are_refused() {
        let app = mock_desktop_app();
        let mut refused: Vec<String> = [
            '(', ')', '{', '}', '+', '?', '*', '!', '$', ',', ';', '=', '~',
        ]
        .into_iter()
        .map(|ch| format!("https://pattern{ch}host--0a1b2c3d4e5f.p1.proxy.chan.app"))
        .collect();
        refused.extend([
            "https://pattern(a)--0a1b2c3d4e5f.p1.proxy.chan.app".to_string(),
            "https://pattern{a}--0a1b2c3d4e5f.p1.proxy.chan.app".to_string(),
        ]);

        for origin in &refused {
            let parsed = url::Url::parse(origin)
                .unwrap_or_else(|e| panic!("{origin} must reach the origin guard: {e}"));
            assert!(
                exact_origin_remote_urls(origin).is_err(),
                "{origin} must be refused by exact_origin_remote_urls"
            );
            let minted = catch_unwind(AssertUnwindSafe(|| mint_exact_origin_grant(&app, origin)))
                .unwrap_or_else(|_| panic!("{origin} must return Err instead of panicking"));
            assert!(
                minted.is_err(),
                "{origin} must be refused by mint_exact_origin_grant"
            );
            assert!(!is_minted(origin), "{origin} must not enter the minted set");
            let parsed_origin = parsed.origin().ascii_serialization();
            assert!(
                !is_minted(&parsed_origin),
                "{parsed_origin} must not enter the minted set"
            );
        }

        // Valid host shapes still pass canonicalization and pattern checks.
        assert_eq!(
            exact_origin_remote_urls(EXACT_ORIGIN).unwrap(),
            vec![EXACT_ORIGIN.to_string()]
        );
        assert_eq!(
            exact_origin_remote_urls("http://dev_box.local:8787").unwrap(),
            vec!["http://dev_box.local:8787".to_string()]
        );
        assert_eq!(
            exact_origin_remote_urls("HTTPS://Alice--0A1B2C3D4E5F.P1.Proxy.Chan.APP:443").unwrap(),
            vec![EXACT_ORIGIN.to_string()]
        );
        assert_eq!(
            exact_origin_remote_urls("http://127.0.0.1:8787").unwrap(),
            vec!["http://127.0.0.1:8787".to_string()]
        );
        assert_eq!(
            exact_origin_remote_urls("http://[::1]:8787").unwrap(),
            vec![r"http://[\:\:1]:8787".to_string()]
        );
    }

    /// Escaped IPv6 literal origins parse as Tauri remote URL patterns that
    /// match only that scheme, address and port.
    #[test]
    fn an_ipv6_literal_origin_is_a_pattern_for_that_origin_only() {
        let urls = exact_origin_remote_urls("http://[::1]:7011").unwrap();
        assert_eq!(urls, vec![r"http://[\:\:1]:7011".to_string()]);
        assert_eq!(
            exact_origin_remote_urls("http://[0:0::1]:7011").unwrap(),
            vec![r"http://[\:\:1]:7011".to_string()]
        );
        assert_eq!(
            exact_origin_remote_urls("https://[::1]").unwrap(),
            vec![r"https://[\:\:1]".to_string()]
        );

        let pattern: RemoteUrlPattern = urls[0]
            .parse()
            .expect("escaped IPv6 origin parses as a RemoteUrlPattern");
        assert!(pattern.test(&url::Url::parse("http://[::1]:7011/w/notes").unwrap()));
        assert!(!pattern.test(&url::Url::parse("http://[::1]:7012/").unwrap()));
        assert!(!pattern.test(&url::Url::parse("https://[::1]:7011/").unwrap()));
        assert!(!pattern.test(&url::Url::parse("http://[::2]:7011/").unwrap()));
    }

    /// Minting an IPv6 literal origin deduplicates on the unescaped canonical
    /// origin and grants IPC only to `lib-*` windows on that exact origin.
    #[test]
    fn ipv6_origin_mint_deduplicates_on_canonical_origin_and_grants_ipc() {
        let app = mock_desktop_app();
        let granted_page = "http://[::1]:7019/w/notes";
        let other_port_page = "http://[::1]:7020/w/notes";
        let lib = lib_window(&app, "lib-ipv6", granted_page);
        assert!(
            invoke_from(&lib, granted_page, "platform_os").is_err(),
            "IPv6 origin must be denied before the mint"
        );

        assert_eq!(
            mint_exact_origin_grant(&app, "http://[::1]:7019"),
            Ok(true),
            "first mint for the IPv6 origin installs the capability"
        );
        assert_eq!(
            mint_exact_origin_grant(&app, "http://[0:0::1]:7019"),
            Ok(false),
            "a non-canonical spelling of the same IPv6 origin deduplicates"
        );
        assert!(
            is_minted("http://[::1]:7019"),
            "the minted set records the unescaped canonical origin"
        );

        assert_eq!(
            invoke_from(&lib, granted_page, "platform_os"),
            Ok("stub-os".into()),
            "a lib-* window on the minted IPv6 origin reaches its granted commands"
        );
        assert_eq!(
            invoke_from(&lib, granted_page, "gateway_csrf_token"),
            Ok("stub-csrf".into()),
            "a lib-* window on the minted IPv6 origin reaches gateway_csrf_token"
        );
        assert!(
            invoke_from(&lib, other_port_page, "platform_os").is_err(),
            "another port on the same IPv6 host stays denied by ACL"
        );
        assert!(
            invoke_from(&lib, other_port_page, "gateway_csrf_token").is_err(),
            "another port on the same IPv6 host cannot read gateway_csrf_token"
        );
    }

    #[test]
    fn close_preflight_and_tmux_detach_commands_reach_workspace_and_gateway_windows() {
        let app = mock_desktop_app();
        let watched = lib_window(&app, WATCHED_LABEL, WATCHED_PAGE);
        let commands = [
            ("close_preflight_register", "stub-preflight-register"),
            ("close_preflight_ack", "stub-preflight-ack"),
            ("close_preflight_report", "stub-preflight-report"),
            ("close_preflight_finalized", "stub-preflight-finalized"),
            ("request_tmux_detach", "stub-tmux-detach"),
        ];
        for (cmd, _) in commands {
            assert!(
                invoke_from(&watched, WATCHED_PAGE, cmd).is_err(),
                "{cmd} must be denied on a gateway origin before minting"
            );
        }
        app.add_capability(production_json())
            .expect("add_capability returned Ok");
        let local = lib_window(&app, "local::preflight-1", "http://127.0.0.1:4090/");
        for (cmd, expected) in commands {
            assert_eq!(
                invoke_from(&watched, WATCHED_PAGE, cmd),
                Ok(expected.into()),
                "{cmd} must reach minted gateway lib-* windows"
            );
            assert_eq!(
                invoke_from(&local, "http://127.0.0.1:4090/", cmd),
                Ok(expected.into()),
                "{cmd} must reach loopback local::* windows"
            );
            assert!(
                invoke_from(&watched, SIBLING_PAGE, cmd).is_err(),
                "{cmd} must stay denied on a sibling gateway origin"
            );
        }
    }
}
