//! The mobile app's local config.
//!
//! The chan registry (`~/.chan/config.toml`) is the source of truth
//! for which workspaces exist. This file holds only app-local
//! state that has no place in chan proper; [`Config`]'s field docs list
//! it.
//!
//! Per-workspace serve URLs are intentionally NOT persisted: chan rotates
//! the bearer token on every `chan serve`, so a saved URL would
//! decay to garbage between launches. The URL lives in `AppState`
//! in memory while a serve is running, and the webview
//! reloads it fresh on every On toggle.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chan_server::{
    DevserverEntry, DevserverInput, DevserverRegistry, DevserverStatus, GatewayEntry, GatewayInput,
    GatewayRegistry, WireguardKeyOutcome,
};
use serde::{Deserialize, Serialize};

use crate::devserver::DevserverConns;

/// A devserver the desktop dials out to: a headless `chan devserver`
/// running on some box (often reached over an `ssh -L` local forward).
/// A devserver is a multi-workspace aggregator: the desktop groups its
/// workspaces under one `[DEVSERVER {host}]` launcher section and drives
/// them through the devserver's management API.
///
/// This struct is the *local* connection recipe only: the full devserver URL
/// (scheme included) the desktop dials plus the user's connect `script` (the
/// control terminal runs it, e.g. an `ssh -L` invocation). The devserver owns
/// the per-workspace URLs/tokens and their lifecycle; the desktop persists
/// just enough to re-offer the connection and re-open its windows.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Devserver {
    /// Stable desktop-local identifier used for row actions, window
    /// restore, and the in-memory connection-state map. Not sent to the
    /// devserver.
    pub id: String,
    /// The full devserver URL the desktop dials, scheme included
    /// (`https://box.example.com:8787`, or `http://127.0.0.1:8787` for an
    /// `ssh -L` loopback forward). The scheme is load-bearing: the dial path
    /// branches raw-tunnel vs proxied-HTTPS on it. The parsed host is also the
    /// default
    /// `[DEVSERVER {host}]` section label until the devserver reports its own
    /// `host_label`. A missing port defaults from the scheme at dial time.
    pub url: String,
    /// The connect script the CONTROL TERMINAL runs in its PTY (typically
    /// an `ssh user@box -L {port}:localhost:{port} chan devserver ...`).
    /// It blocks for the life of the session; its return means the
    /// session ended (the CONTROL TERMINAL then offers re-run / disconnect).
    #[serde(default)]
    pub script: String,
    /// Optional user label for the launcher section header and window
    /// titles. Empty falls back to the URL host.
    #[serde(default)]
    pub label: String,
    /// The legacy location of the devserver's bearer token, in clear in this
    /// file. It is read only so a start can move it into the platform store
    /// ([`migrate_direct_tokens`]); new writes leave it empty, and an empty
    /// value is not written. Write-only over the launcher wire: the registry
    /// reports a token's presence via `has_token` and never echoes it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    /// The bearer token lives in the platform store under
    /// [`crate::auth::direct_account`] of this row's id.
    #[serde(default, skip_serializing_if = "is_false")]
    pub token_stored: bool,
    /// Wall-clock millis when the devserver was added.
    #[serde(default)]
    pub added_at: u64,
    /// Whether the control terminal auto-hides on a successful connect (the
    /// devserver form's "auto-hide control terminal on success" checkbox). The
    /// connect flow reads it to hide the control terminal programmatically (no
    /// bury notice) once connected.
    #[serde(default)]
    pub auto_hide_control: bool,
    /// Read-only markers found in config files written by the pick-one
    /// gateway flow: the picked devserver's OWNER username plus its full id.
    /// The startup migration converts such a row into a [`Gateway`] entry
    /// (and clears them on a row it keeps). Never written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_devserver_id: Option<String>,
}

/// A legacy bearer token, in its field or as a `t` in the address, stays out
/// of debug output and so out of any log line or assertion message that
/// formats a row.
impl std::fmt::Debug for Devserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let token = if self.token.trim().is_empty() {
            ""
        } else {
            "<redacted>"
        };
        f.debug_struct("Devserver")
            .field("id", &self.id)
            .field("url", &display_devserver_url(&self.url))
            .field("script", &self.script)
            .field("label", &self.label)
            .field("token", &token)
            .field("token_stored", &self.token_stored)
            .field("added_at", &self.added_at)
            .field("auto_hide_control", &self.auto_hide_control)
            .field("gateway_owner", &self.gateway_owner)
            .field("gateway_devserver_id", &self.gateway_devserver_id)
            .finish()
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Persisted consent for one shared devserver's exact gateway identity.
/// Labels, proxy origins, and short discriminators are intentionally absent:
/// authority is keyed by immutable owner UUID plus the full devserver id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeDevserverTrust {
    /// None only on legacy records. Legacy username-keyed trust is retained
    /// for readable config migration but never authorizes native IPC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<uuid::Uuid>,
    pub owner: String,
    pub devserver_id: String,
}

/// A gateway the desktop holds an account-level connection to: the public
/// identity origin the user added on the launcher's Gateways screen. The
/// desktop signs in once per gateway account, polls the gateway's devserver
/// roster, and synthesizes the rostered devservers into the launcher list.
/// Only this connection recipe persists; roster rows are volatile and the
/// account PAT lives in the OS keyring (keyed by the identity origin), so a
/// removed-then-re-added gateway reconnects without a fresh sign-in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Gateway {
    /// Stable desktop-minted id (`gw-` + 8 lowercase hex). The hex segment
    /// (sans prefix) rides inside synthesized devserver row ids, whose
    /// charset is pinned to `[A-Za-z0-9_-]`.
    pub id: String,
    /// The gateway's public identity origin, scheme included, no path
    /// (`https://gw.chan.app`). Normalized to an origin at add time.
    pub url: String,
    /// Optional user label for the gateway badge; empty falls back to the
    /// URL host.
    #[serde(default)]
    pub label: String,
    /// Connect intent: enabled gateways auto-connect at startup. Connect
    /// persists `true`, disconnect persists `false`. Defaults `true` so a
    /// hand-added row behaves like a freshly added one.
    #[serde(default = "gateway_enabled_default")]
    pub enabled: bool,
    /// Wall-clock millis when the gateway was added (or when its legacy
    /// devserver row was converted).
    #[serde(default)]
    pub added_at: u64,
    /// Shared devservers the user has allowed to receive native IPC. Trust is
    /// scoped by this enclosing gateway row and survives disconnect/restart;
    /// removing the gateway removes the records with it.
    #[serde(default)]
    pub native_trust: Vec<NativeDevserverTrust>,
    /// A hand-written or unmigrated enrollment wg-quick file. It keeps
    /// its single-tunnel meaning; enrolled parameters use their key file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard: Option<PathBuf>,
    /// The public half of the WireGuard key generated for this gateway,
    /// base64 as `wg` prints it; the private half is in the row's key file
    /// under the desktop's `wireguard` directory and nowhere else. Absent
    /// until a key is generated, and left off the file then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_public_key: Option<String>,
    /// Selected immutable generated key; absent rows use the legacy id.key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_key_file: Option<PathBuf>,
    /// An exposed key cannot be reused after an unknown authorization outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_pending_enrollment: Option<PendingEnrollment>,
    /// The key the gateway enrolled at the last sign-in that sent one. A
    /// generated key that differs, a replaced one among them, is not
    /// enrolled yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_enrolled_key: Option<String>,
    /// Host map accompanying an unmigrated enrollment file. Once migrated,
    /// each ingress carries its own map in `wireguard_enrollment`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wireguard_hosts: Vec<WireguardHost>,
    /// Enrolled tunnel parameters. The private key stays in its owner-only
    /// file; `wireguard` is reserved for a hand-written or unmigrated file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_enrollment: Option<WireguardEnrollment>,
    /// An obsolete owned client file whose removal follows a kept enrollment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_cleanup: Option<WireguardCleanup>,
    /// Validated destinations retained independently of live tunnel state.
    #[serde(default, skip_serializing_if = "WireguardProtection::is_empty")]
    pub wireguard_protection: WireguardProtection,
}

/// Durable ownership of a key exposed to one authorization attempt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingEnrollment {
    pub attempt_id: String,
    pub public_key: String,
}

/// Public routing policy; contains no private key or session material.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardProtection {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<String>,
}

impl WireguardProtection {
    pub(crate) fn is_empty(&self) -> bool {
        self.hosts.is_empty() && self.networks.is_empty()
    }

    pub(crate) fn retain(&mut self, other: &Self) {
        self.hosts.extend(other.hosts.iter().cloned());
        self.hosts.sort();
        self.hosts.dedup();
        self.networks.extend(other.networks.iter().cloned());
        self.networks.sort();
        self.networks.dedup();
    }
}

/// Byte ownership survives later changes to the enrolled key or parameters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardCleanup {
    pub path: PathBuf,
    pub sha256: String,
}

/// Shared client settings and each node's peer, without private material.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardEnrollment {
    pub key_file: PathBuf,
    pub addresses: Vec<String>,
    pub allowed_ips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_keepalive: Option<u16>,
    pub ingresses: Vec<WireguardIngress>,
}

/// One name of a gateway's host map as the row stores it: an exact
/// lowercase DNS name, or `*.` and one, matching every label depth below it,
/// with the tunnel addresses it is reached at. The serde mirror of
/// chan-wireguard's `HostRoute`, which carries no serde of its own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardHost {
    pub name: String,
    pub addresses: Vec<std::net::IpAddr>,
}

/// One gateway node's WireGuard interface and the names it routes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardIngress {
    pub id: String,
    pub endpoint: String,
    pub public_key: String,
    pub hosts: Vec<WireguardHost>,
}

impl Gateway {
    pub fn trusts_native(&self, owner_user_id: uuid::Uuid, devserver_id: &str) -> bool {
        self.native_trust.iter().any(|trust| {
            trust.owner_user_id == Some(owner_user_id) && trust.devserver_id == devserver_id
        })
    }
}

/// Read one persisted shared-devserver trust decision. The gateway row is the
/// outer trust boundary, so an absent gateway is an error rather than an
/// untrusted answer that might hide a mid-flight removal.
pub fn native_trust(
    store: &Arc<Mutex<ConfigStore>>,
    gateway_id: &str,
    owner_user_id: uuid::Uuid,
    devserver_id: &str,
) -> Result<bool, String> {
    let cfg = store.lock().unwrap().get().map_err(|e| e.to_string())?;
    let gateway = cfg.gateway(gateway_id)?;
    Ok(gateway.trusts_native(owner_user_id, devserver_id))
}

/// Persist or remove one exact shared-devserver trust tuple. Returns whether
/// the file changed; repeated PUT/DELETE operations are idempotent.
pub fn set_native_trust(
    store: &Arc<Mutex<ConfigStore>>,
    gateway_id: &str,
    owner_user_id: uuid::Uuid,
    owner: &str,
    devserver_id: &str,
    trusted: bool,
) -> Result<bool, String> {
    let mut store = store.lock().unwrap();
    let mut cfg = store.get().map_err(|e| e.to_string())?;
    let gateway = cfg.gateway_mut(gateway_id)?;
    let present = gateway.trusts_native(owner_user_id, devserver_id);
    if present == trusted {
        return Ok(false);
    }
    if trusted {
        gateway.native_trust.push(NativeDevserverTrust {
            owner_user_id: Some(owner_user_id),
            owner: owner.to_string(),
            devserver_id: devserver_id.to_string(),
        });
    } else {
        gateway.native_trust.retain(|trust| {
            trust.owner_user_id != Some(owner_user_id) || trust.devserver_id != devserver_id
        });
    }
    store.save(&cfg).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Cleanup-only removal for a roster row that disappeared before its UUID can
/// be read from the new snapshot. This never grants authority.
pub fn prune_native_trust_by_label(
    store: &Arc<Mutex<ConfigStore>>,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
) -> Result<bool, String> {
    let mut store = store.lock().unwrap();
    let mut cfg = store.get().map_err(|e| e.to_string())?;
    let gateway = cfg.gateway_mut(gateway_id)?;
    let before = gateway.native_trust.len();
    gateway
        .native_trust
        .retain(|trust| trust.owner != owner || trust.devserver_id != devserver_id);
    if gateway.native_trust.len() == before {
        return Ok(false);
    }
    store.save(&cfg).map_err(|e| e.to_string())?;
    Ok(true)
}

fn gateway_enabled_default() -> bool {
    true
}

const MAX_RETIRED_EMBEDDED_PORTS: usize = 16;

/// The ports the launcher draws a fresh origin from. The app draws them
/// itself (`bind_embedded_port`), since the OS hands out neighbouring ports
/// on Darwin, and only a tunnel port in this range is kept from the
/// launcher: no other can be its origin.
pub(crate) const LAUNCHER_PORTS: std::ops::RangeInclusive<u16> = 49152..=65535;

/// The ports a tunnel that asks for port 0 draws from: below the launcher's,
/// so such a tunnel never takes a place among the kept tunnel ports.
pub(crate) const TUNNEL_PICK_PORTS: std::ops::RangeInclusive<u16> = 32768..=49151;

/// A port drawn at random from `range`.
pub(crate) fn draw_port(range: &std::ops::RangeInclusive<u16>) -> io::Result<u16> {
    let mut bytes = [0u8; 4];
    getrandom::getrandom(&mut bytes).map_err(io::Error::other)?;
    let span = u32::from(*range.end() - *range.start()) + 1;
    Ok(*range.start() + (u32::from_le_bytes(bytes) % span) as u16)
}

/// The most ports in [`LAUNCHER_PORTS`] `cs tunnel` listeners may ever hold.
/// Each is kept from the launcher for good, so the cap leaves the launcher
/// thousands of ports to draw from.
pub(crate) const MAX_TUNNEL_PORTS: usize = 1024;

/// The refusal of a new tunnel port in [`LAUNCHER_PORTS`] past
/// [`MAX_TUNNEL_PORTS`], with what to ask for instead.
pub(crate) fn tunnel_ports_full() -> String {
    let from = LAUNCHER_PORTS.start();
    format!(
        "the phone app keeps every port from {from} up that a tunnel used away from its own \
         pages and holds {MAX_TUNNEL_PORTS}, its limit; ask for a port below {from}, for 0, \
         or for one an earlier cs tunnel used"
    )
}

/// Move `port` to the newest end of a bounded port list, dropping the oldest
/// past `bound`.
fn push_port(ports: &mut Vec<u16>, port: u16, bound: usize) {
    if port == 0 {
        return;
    }
    ports.retain(|existing| *existing != port);
    ports.push(port);
    if ports.len() > bound {
        ports.remove(0);
    }
}

fn push_retired_embedded_port(ports: &mut Vec<u16>, port: u16) {
    push_port(ports, port, MAX_RETIRED_EMBEDDED_PORTS);
}

/// A port list read leniently: entries that are not ports are dropped.
fn ports_from_json(raw: serde_json::Value, bound: usize) -> Vec<u16> {
    let mut ports = Vec::new();
    if let Some(items) = raw.as_array() {
        for item in items {
            if let Some(port) = item.as_u64().and_then(|port| u16::try_from(port).ok()) {
                push_port(&mut ports, port, bound);
            }
        }
    }
    ports
}

fn retired_embedded_ports<'de, D>(deserializer: D) -> Result<Vec<u16>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = serde_json::Value::deserialize(deserializer)?;
    Ok(ports_from_json(raw, MAX_RETIRED_EMBEDDED_PORTS))
}

fn tunnel_ports<'de, D>(deserializer: D) -> Result<Vec<u16>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Every port in the launcher's range is kept, in order and once: the list
    // never drops one. No other port can be the launcher's origin.
    let raw = serde_json::Value::deserialize(deserializer)?;
    let mut seen = std::collections::HashSet::new();
    Ok(raw
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_u64().and_then(|port| u16::try_from(port).ok()))
        .filter(|port| LAUNCHER_PORTS.contains(port) && seen.insert(*port))
        .collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Client session name presented by native windows; empty keeps automatic naming.
    #[serde(default)]
    pub client_session_name: String,
    /// Preferred loopback port for the embedded local server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded_port: Option<u16>,
    /// Recently retired launcher ports are private transport state, not UI settings.
    #[serde(
        default,
        deserialize_with = "retired_embedded_ports",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub(crate) embedded_retired_ports: Vec<u16>,
    /// Loopback ports in [`LAUNCHER_PORTS`] a `cs tunnel` listener has held,
    /// never dropped and at most [`MAX_TUNNEL_PORTS`]. The launcher never
    /// takes one as its origin: a tunnelled page may have left cache entries
    /// or a service worker on it. Private transport state, like the retired
    /// ports.
    #[serde(
        default,
        deserialize_with = "tunnel_ports",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub(crate) tunnel_ports: Vec<u16>,
    /// Configured devservers (multi-workspace aggregators the desktop
    /// dials out to). Each renders its own `[DEVSERVER {host}]` launcher
    /// section. The per-workspace URLs/tokens are NOT persisted (the
    /// devserver rotates them); only the connection recipe is.
    #[serde(default)]
    pub devservers: Vec<Devserver>,
    /// Configured gateways: account-level connections whose devserver
    /// rosters the desktop synthesizes into the launcher list. Only the
    /// connection recipe persists (see [`Gateway`]); the rostered rows are
    /// volatile. `#[serde(default)]`: configs predating gateways read empty,
    /// and a downgrade ignores the unknown field.
    #[serde(default)]
    pub gateways: Vec<Gateway>,
    /// The LOCAL library's pane-highlight colour (hex `#rrggbb`), or `None` for
    /// the default accent. Backs the [`LocalColorStore`](chan_server::LocalColorStore)
    /// the host reads when minting local windows (terminals + workspaces). The
    /// launcher's local-colour route writes it; the per-devserver colour lives on
    /// each [`Devserver`].
    #[serde(default)]
    pub local_color: Option<String>,
    /// The launcher's light/dark choice (`"dark"` / `"light"`), or `None` to
    /// follow the OS (the default, so shipping this changes nothing until the
    /// user first toggles). Backs the [`LocalThemeStore`](chan_server::LocalThemeStore)
    /// that local standalone terminal windows read + watch; the launcher's
    /// local-theme route writes it. Remote and devserver terminals are unaffected
    /// (their host installs no store).
    #[serde(default)]
    pub launcher_theme: Option<String>,
}

impl Config {
    /// The ports the launcher never takes as its origin: its own retired
    /// ones and every port in its range a tunnel held.
    pub(crate) fn launcher_excluded_ports(&self) -> Vec<u16> {
        let mut ports = self.embedded_retired_ports.clone();
        ports.extend(&self.tunnel_ports);
        ports
    }
}

/// An app without a `config.json` runs with the empty object's config, so a
/// missing file and a file that predates a field agree on every default by
/// construction.
impl Default for Config {
    fn default() -> Self {
        serde_json::from_str("{}").expect("an empty object deserializes as a Config")
    }
}

impl Config {
    /// The gateway row `id`, or the "no gateway" refusal every lookup gives.
    fn gateway(&self, id: &str) -> Result<&Gateway, String> {
        self.gateways
            .iter()
            .find(|gateway| gateway.id == id)
            .ok_or_else(|| format!("no gateway {id}"))
    }

    /// Mutable [`Self::gateway`].
    fn gateway_mut(&mut self, id: &str) -> Result<&mut Gateway, String> {
        self.gateways
            .iter_mut()
            .find(|gateway| gateway.id == id)
            .ok_or_else(|| format!("no gateway {id}"))
    }
}

pub struct ConfigStore {
    path: PathBuf,
    /// See [`ConfigStore::direct_token_writes`].
    direct_token_writes: Arc<Mutex<()>>,
    #[cfg(test)]
    save_failure: Option<SaveFailure>,
    #[cfg(test)]
    read_failure: bool,
}

#[cfg(test)]
struct SaveFailure {
    after_publication: bool,
    skip: usize,
    repeat: bool,
    readback_error: bool,
}

impl ConfigStore {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            path: config_path()?,
            direct_token_writes: Arc::default(),
            #[cfg(test)]
            save_failure: None,
            #[cfg(test)]
            read_failure: false,
        })
    }

    /// Test-only store at an explicit path; production stores resolve
    /// their path through [`ConfigStore::new`].
    #[cfg(test)]
    pub(crate) fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            direct_token_writes: Arc::default(),
            save_failure: None,
            #[cfg(test)]
            read_failure: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_save_for_test(&mut self, after_publication: bool, skip: usize) {
        self.save_failure = Some(SaveFailure {
            after_publication,
            skip,
            repeat: false,
            readback_error: false,
        });
    }

    #[cfg(test)]
    pub(crate) fn fail_reads_for_test(&mut self) {
        self.read_failure = true;
    }

    #[cfg(test)]
    pub(crate) fn fail_saves_for_test(&mut self, after_publication: bool, skip: usize) {
        self.save_failure = Some(SaveFailure {
            after_publication,
            skip,
            repeat: true,
            readback_error: false,
        });
    }

    #[cfg(test)]
    fn fail_save_and_readback_for_test(&mut self) {
        self.save_failure = Some(SaveFailure {
            after_publication: true,
            skip: 0,
            repeat: false,
            readback_error: true,
        });
    }

    #[cfg(test)]
    fn check_save_failure(&mut self, after_publication: bool) -> io::Result<()> {
        if let Some(failure) = self.save_failure.as_mut() {
            if failure.after_publication == after_publication {
                if failure.skip == 0 {
                    self.read_failure |= failure.readback_error;
                    if !failure.repeat {
                        self.save_failure = None;
                    }
                    return Err(io::Error::other("injected config save failure"));
                }
                failure.skip -= 1;
            }
        }
        Ok(())
    }

    /// The lock that serializes changes to direct devserver tokens. A change
    /// holds it from its platform store call to its config save, the store
    /// call made without the store lock, and a connect reads a row's address
    /// and token under it, so it never pairs the address in the file with a
    /// token stored for the address an edit is moving the row to. Lock it
    /// before the store lock and never while holding that one.
    pub(crate) fn direct_token_writes(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.direct_token_writes)
    }

    /// The directory of the gateways' WireGuard key and client files:
    /// `wireguard` beside this file, `<chan home>/desktop/wireguard`.
    pub fn wireguard_dir(&self) -> PathBuf {
        self.path.with_file_name("wireguard")
    }

    /// The marker of the one-time WebView cache clean-up, beside this file
    /// ([`crate::webview_cache`]).
    pub fn webview_cache_marker(&self) -> PathBuf {
        self.path.with_file_name("webview-cache-cleared")
    }

    pub fn get(&self) -> io::Result<Config> {
        #[cfg(test)]
        if self.read_failure {
            return Err(io::Error::other("injected config read failure"));
        }
        match fs::read(&self.path) {
            Ok(bytes) => {
                let mut cfg: Config = serde_json::from_slice(&bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let dir = self.wireguard_dir();
                for gateway in &mut cfg.gateways {
                    for path in [
                        gateway.wireguard_key_file.as_mut(),
                        gateway
                            .wireguard_enrollment
                            .as_mut()
                            .map(|entry| &mut entry.key_file),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        *path =
                            crate::wireguard_keys::resolve_stored_key_path(&dir, &gateway.id, path);
                    }
                }
                Ok(cfg)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e),
        }
    }

    /// Store a chosen embedded port without replacing an existing preference.
    pub(crate) fn save_embedded_port_if_absent(&mut self, port: u16) -> io::Result<()> {
        let mut cfg = self.get()?;
        if cfg.embedded_port.is_none() || cfg.embedded_port == Some(0) {
            cfg.embedded_port = Some(port);
            self.save(&cfg)?;
        }
        Ok(())
    }

    /// Keep a port a tunnel listened on from ever being the launcher's
    /// origin. Only a port in [`LAUNCHER_PORTS`] can be one, so no other is
    /// kept. A kept port is never dropped; past [`MAX_TUNNEL_PORTS`] a new
    /// one is an error.
    pub(crate) fn record_tunnel_port(&mut self, port: u16) -> io::Result<()> {
        if !LAUNCHER_PORTS.contains(&port) {
            return Ok(());
        }
        let context = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("recording the tunnel's port failed: {error}"),
            )
        };
        let mut cfg = self.get().map_err(context)?;
        if cfg.tunnel_ports.contains(&port) {
            return Ok(());
        }
        if cfg.tunnel_ports.len() >= MAX_TUNNEL_PORTS {
            return Err(io::Error::other(tunnel_ports_full()));
        }
        cfg.tunnel_ports.push(port);
        self.save(&cfg).map_err(context)
    }

    /// Forget the current launcher origin after its listener fails identity proof.
    pub(crate) fn retire_embedded_port(&mut self, active_port: u16) -> io::Result<()> {
        let mut cfg = self.get()?;
        if let Some(saved) = cfg.embedded_port.take() {
            push_retired_embedded_port(&mut cfg.embedded_retired_ports, saved);
        }
        push_retired_embedded_port(&mut cfg.embedded_retired_ports, active_port);
        self.save(&cfg)?;
        Ok(())
    }

    /// This file can hold devserver bearer tokens and token-bearing URLs (a
    /// row whose token a start could not move into the platform store), so it
    /// is written like the token stores it sits beside: through
    /// chan-workspace's atomic_write (tempfile + fsync of the file AND the
    /// parent dir + rename), then narrowed to 0600 on unix. A plain write and
    /// rename would leave the token at the process umask with no fsync behind
    /// the publication.
    ///
    /// atomic_write carries an existing file's mode across the rename, so the
    /// chmod runs on every save rather than only where the file is created:
    /// a config that reaches this process group- or world-readable does not
    /// stay that way.
    pub fn save(&mut self, cfg: &Config) -> io::Result<()> {
        #[cfg(test)]
        self.check_save_failure(false)?;
        // Container locations can change while the app's files survive.
        // Only managed key references are stored relative to this config.
        let mut stored = cfg.clone();
        let dir = self.wireguard_dir();
        for gateway in &mut stored.gateways {
            for path in [
                gateway.wireguard_key_file.as_mut(),
                gateway
                    .wireguard_enrollment
                    .as_mut()
                    .map(|entry| &mut entry.key_file),
            ]
            .into_iter()
            .flatten()
            {
                *path = crate::wireguard_keys::stored_key_path(&dir, &gateway.id, path);
            }
        }
        let bytes = serde_json::to_vec_pretty(&stored)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        chan_workspace::fs_ops::atomic_write(&self.path, &bytes)
            .map_err(|e| io::Error::other(e.to_string()))?;
        #[cfg(test)]
        self.check_save_failure(true)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

/// Side effect run after a devserver row is removed via the registry's
/// [`remove`](DevserverRegistry::remove) (the HTTP `DELETE` path), so that path
/// reaps a live connection/windows (the desktop's `teardown_devserver_connection`).
/// Set once, after the Tauri `AppHandle` exists (the registry installs before it),
/// via the shared [`OnceLock`] cell -- the chan-server-side registry can't see
/// the `AppHandle` directly, so the desktop injects the teardown as a closure.
/// The returned handle lets async gateway policy paths await teardown before a
/// reconnect; the synchronous registry-remove path explicitly detaches it.
/// A no-op when nothing is live (removing a not-connected devserver).
pub type DevserverRemoveHook =
    Arc<dyn Fn(&str) -> tauri::async_runtime::JoinHandle<()> + Send + Sync>;

/// chan-desktop's [`DevserverRegistry`] implementation -- the bridge the
/// launcher's `/api/library/devservers` routes reach through
/// [`WorkspaceHost::devserver_registry`](chan_server::WorkspaceHost::devserver_registry).
/// It wraps the SHARED [`ConfigStore`] handle (the same `Arc<Mutex<ConfigStore>>`
/// the desktop's own commands and window geometry use), so every config
/// write -- devserver CRUD and window state -- serializes
/// through one lock and can't lose an update to a concurrent full-file rewrite.
///
/// The token is write-only: `add`/`update` accept it, `list` and the returned
/// entry only report [`has_token`](DevserverEntry::has_token). A blank/absent
/// token on update keeps the stored one unless the caller sets `clear_token`.
/// The token itself lives in the platform store under the row id
/// ([`crate::auth::direct_account`]), never in the config file.
pub struct DevserverConfigRegistry {
    store: Arc<Mutex<ConfigStore>>,
    /// Serializes `add`, `update` and `remove`, each held for the whole
    /// operation. They release the store lock around platform store calls,
    /// which can block for seconds, so `list` and connects never wait on
    /// them; this lock keeps two edits from interleaving in that gap. It is
    /// the store's [`ConfigStore::direct_token_writes`], so a connect reads a
    /// row's address and token before or after an edit, never inside one.
    writes: Arc<Mutex<()>>,
    /// Filled (once the `AppHandle` exists) with the live-connection teardown;
    /// `remove` fires it after dropping a row so the HTTP `DELETE` reaps the
    /// same connection/windows the Tauri command does. Empty until then (and on
    /// headless surfaces) -- `remove` then only drops the config row.
    on_remove: Arc<OnceLock<DevserverRemoveHook>>,
    /// The live connection map (shared with `AppState.devservers`), so `list`
    /// reports each row's [`DevserverEntry::status`] -- the launcher shows
    /// Connect vs Disconnect + gates Edit read-only off it.
    conns: Arc<DevserverConns>,
    /// Devservers with a connect request currently in flight. Shared with
    /// `AppState.devserver_connecting`, so list reports `connecting` during the
    /// coalesced dial attempt.
    connecting: Arc<Mutex<HashSet<String>>>,
    /// The connected-devserver feed (shared with `AppState.devserver_feed`), so
    /// `list` resolves each row's `library_id` from the live window snapshot.
    /// `WorkspaceHost::pane_color` matches a devserver window's `library_id`
    /// against these entries to find its colour, so the projection MUST carry it.
    feed: Arc<crate::DevserverFeed>,
    /// The gateway runtime map (shared with `AppState.gateway_manager`):
    /// `list` appends one synthesized row per rostered gateway devserver,
    /// so connected gateways' devservers appear beside the persisted rows.
    gateway_manager: Arc<crate::gateway::GatewayManager>,
}

impl DevserverConfigRegistry {
    pub fn new(
        store: Arc<Mutex<ConfigStore>>,
        on_remove: Arc<OnceLock<DevserverRemoveHook>>,
        conns: Arc<DevserverConns>,
        connecting: Arc<Mutex<HashSet<String>>>,
        feed: Arc<crate::DevserverFeed>,
        gateway_manager: Arc<crate::gateway::GatewayManager>,
    ) -> Self {
        let writes = store.lock().unwrap().direct_token_writes();
        Self {
            store,
            writes,
            on_remove,
            conns,
            connecting,
            feed,
            gateway_manager,
        }
    }

    /// `add` for an endpoint not registered yet, with `writes` held: a pasted
    /// token goes into the platform store under the new id before the row is
    /// saved, and comes out again if the row is not saved.
    fn add_row(
        &self,
        url: String,
        input: DevserverInput,
        token: Option<String>,
    ) -> Result<DevserverEntry, String> {
        let id = new_devserver_id();
        if let Some(token) = &token {
            store_io(|| crate::auth::store_direct_token(&id, token))?;
        }
        let entry = Devserver {
            id: id.clone(),
            url,
            script: input.script.unwrap_or_default(),
            label: input.label.unwrap_or_default(),
            token: String::new(),
            token_stored: token.is_some(),
            added_at: now_millis(),
            auto_hide_control: input.auto_hide_control,
            gateway_owner: None,
            gateway_devserver_id: None,
        };
        // A failure carries whether the row is known to be absent from the
        // file, the only case in which its token belongs to no row.
        let unsaved = {
            let mut store = self.store.lock().unwrap();
            match store.get() {
                Ok(mut cfg) => {
                    cfg.devservers.push(entry.clone());
                    match store.save(&cfg) {
                        Ok(()) => None,
                        Err(error) => {
                            // A save can fail after its rename published the
                            // row (a directory sync or permission error), and
                            // an unreadable file cannot show that it did not.
                            let absent = store
                                .get()
                                .is_ok_and(|cfg| !cfg.devservers.iter().any(|d| d.id == id));
                            Some((error, absent))
                        }
                    }
                }
                Err(error) => Some((error, true)),
            }
        };
        if let Some((error, absent)) = unsaved {
            if token.is_some() && absent {
                clear_unsaved_token(&id);
            }
            return Err(error.to_string());
        }
        Ok(entry_from_devserver(
            &entry,
            &self.conns,
            &self.connecting,
            &self.feed,
        ))
    }
}

/// Project a rostered gateway devserver into a launcher row. The id is the
/// synthesized `gw:` triple; connection state reads the same conns /
/// connecting / feed maps as persisted rows (keyed by that id); the roster
/// supplies label, liveness, and provenance. Synthesized rows carry no
/// local config: no token, no script, no editing.
fn entry_from_roster_row(
    gateway: &Gateway,
    row: &crate::gateway::RosterDevserver,
    conns: &DevserverConns,
    connecting: &Arc<Mutex<HashSet<String>>>,
    feed: &crate::DevserverFeed,
) -> DevserverEntry {
    let id = crate::gateway::synthesized_row_id(&gateway.id, &row.owner, &row.devserver_id);
    let (host, port) = url::Url::parse(&gateway.url)
        .ok()
        .and_then(|u| {
            let host = u.host_str()?.to_string();
            Some((host, u.port_or_known_default().unwrap_or(443)))
        })
        .unwrap_or_else(|| (gateway.url.clone(), 443));
    let (os, pretty_name) = feed.os_of(&id).unwrap_or_default();
    let connection_health = connection_health(&id, conns, feed);
    let rows_hidden = rows_hidden(&id, conns, feed);
    DevserverEntry {
        // Three-way mapping for rostered rows: a live conn reports
        // Connected (the window-feed watchdog still owns quiet-conn
        // Unreachable), an unconnected row follows the roster's online
        // bit - offline rows get the lost dot BEFORE any connect attempt.
        // Gateway-level trouble (the roster fetch failing) stays on the
        // GatewayEntry badge, never painted across rows.
        status: if conns.is_connected(&id) {
            if feed.is_unreachable(&id) {
                DevserverStatus::Unreachable
            } else {
                DevserverStatus::Connected
            }
        } else if connecting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
        {
            DevserverStatus::Connecting
        } else if row.online {
            DevserverStatus::Disconnected
        } else {
            DevserverStatus::Unreachable
        },
        library_id: feed.library_id_of(&id),
        id,
        url: gateway.url.clone(),
        host,
        port,
        label: row.label.clone(),
        script: String::new(),
        has_token: false,
        auto_hide_control: false,
        pending_signin: false,
        os,
        pretty_name,
        gateway_id: Some(gateway.id.clone()),
        gateway_url: gateway.url.clone(),
        shared: row.shared,
        native_trust_required: row.shared
            && !gateway.trusts_native(row.owner_user_id, &row.devserver_id),
        rows_hidden,
        connection_health,
    }
}

/// Whether the feed hides the rows of a connection the app holds, because its
/// workspace poll finds the devserver not answering. A down mark on a row
/// whose connection is gone (the connect script exited, or the connection is
/// being torn down) is not an outage the poll can end.
fn rows_hidden(id: &str, conns: &DevserverConns, feed: &crate::DevserverFeed) -> bool {
    conns.is_connected(id) && feed.is_down(id)
}

/// The connection health of a row whose connection the app holds, read from
/// its window feed; none for a row it does not hold, whatever reading a
/// connection being torn down still keeps.
fn connection_health(
    id: &str,
    conns: &DevserverConns,
    feed: &crate::DevserverFeed,
) -> Option<chan_server::ConnectionHealth> {
    if conns.is_connected(id) {
        feed.connection_health(id)
    } else {
        None
    }
}

/// chan-desktop's [`LocalColorStore`](chan_server::LocalColorStore): the local
/// library's pane-highlight colour persisted in the desktop config
/// (`~/.chan/desktop`, the same shared store the devserver registry and geometry
/// LRU use, so every write serializes through one lock). The host reads it when
/// minting local windows; the launcher's local-colour route writes it.
pub struct LocalColorConfig {
    store: Arc<Mutex<ConfigStore>>,
}

impl LocalColorConfig {
    pub fn new(store: Arc<Mutex<ConfigStore>>) -> Self {
        Self { store }
    }
}

impl chan_server::LocalColorStore for LocalColorConfig {
    fn get(&self) -> Option<String> {
        self.store
            .lock()
            .unwrap()
            .get()
            .ok()
            .and_then(|c| c.local_color)
    }

    fn set(&self, color: Option<String>) -> Result<(), String> {
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        cfg.local_color = color;
        store.save(&cfg).map_err(|e| e.to_string())
    }
}

/// chan-desktop's [`LocalThemeStore`](chan_server::LocalThemeStore): the
/// launcher's light/dark choice persisted in the desktop config (the same
/// shared store the local colour + devserver registry use, so every write
/// serializes through one lock). The host reads it when minting local terminal
/// windows; the launcher's local-theme route writes it.
pub struct LocalThemeConfig {
    store: Arc<Mutex<ConfigStore>>,
}

impl LocalThemeConfig {
    pub fn new(store: Arc<Mutex<ConfigStore>>) -> Self {
        Self { store }
    }
}

impl chan_server::LocalThemeStore for LocalThemeConfig {
    fn get(&self) -> Option<String> {
        self.store
            .lock()
            .unwrap()
            .get()
            .ok()
            .and_then(|c| c.launcher_theme)
    }

    fn set(&self, theme: Option<String>) -> Result<(), String> {
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        cfg.launcher_theme = theme;
        store.save(&cfg).map_err(|e| e.to_string())
    }
}

/// The name the launcher shows for a devserver row: its label, or
/// `host:port` from its address (`devserverName` in the launcher's
/// `Library.svelte`).
pub(crate) fn devserver_name(d: &Devserver) -> String {
    if !d.label.trim().is_empty() {
        return d.label.clone();
    }
    let (host, port) = stored_host_port(&d.url);
    format!("{host}:{port}")
}

/// [`parse_devserver_url`] of a stored address, or, for one that does not
/// parse, the address without its `t` bearer and port 0.
fn stored_host_port(url: &str) -> (String, u16) {
    parse_devserver_url(url).unwrap_or_else(|_| (display_devserver_url(url), 0))
}

/// Split a stored devserver URL into (host, port): the port defaults
/// from the scheme when the URL omits it (`https` 443, `http` 80), so
/// `https://p1.proxy.chan.app` resolves without an explicit port. Bare
/// `host:port` (no scheme) is rejected -- the launcher requires a
/// `scheme://host` URL. The registry projects stored rows through this;
/// the dial path's own parser lives in the devserver module. Its errors name
/// the URL without a `t` bearer.
fn parse_devserver_url(url: &str) -> Result<(String, u16), String> {
    let shown = || display_devserver_url(url);
    let parsed = url::Url::parse(url.trim())
        .map_err(|e| format!("invalid devserver URL {:?}: {e}", shown()))?;
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("devserver URL {:?} has no host", shown()))?
        .to_string();
    let port = parsed.port_or_known_default().ok_or_else(|| {
        format!(
            "devserver URL {:?} has no port and an unknown scheme",
            shown()
        )
    })?;
    Ok((host, port))
}

/// Normalize and validate the desktop dial URL from an explicit URL or the
/// launcher's host and port. The persisted URL identifies the connection.
fn devserver_url(input: &DevserverInput) -> Result<String, String> {
    if let Some(url) = input
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return crate::devserver::normalize_devserver_url(url);
    }
    let host = input.host.trim();
    if host.is_empty() {
        return Err("devserver host is required".to_string());
    }
    let url = format!("http://{host}:{}", input.port);
    crate::devserver::normalize_devserver_url(&url)
}

/// The origin a saved direct address is dialed at, or None when it does not
/// parse.
fn direct_origin_of(url: &str) -> Option<String> {
    crate::devserver::direct_conn(url, "")
        .ok()
        .map(|conn| crate::devserver::conn_base_origin(&conn))
}

/// Project a stored devserver to the launcher entry, exposing host and port, token presence, live connection status, and cached feed metadata without exposing the token.
fn entry_from_devserver(
    d: &Devserver,
    conns: &DevserverConns,
    connecting: &Arc<Mutex<HashSet<String>>>,
    feed: &crate::DevserverFeed,
) -> DevserverEntry {
    // The desktop stores the dial URL (formed from the user's host+port); the wire
    // entry exposes host+port. A stored URL is always valid (add/update validate
    // it), so the parse should not fail; fall back defensively.
    let (host, port) = stored_host_port(&d.url);
    // The self-reported OS, cached in the feed at connect (empty before the first
    // connect or from a devserver too old to report it).
    let (os, pretty_name) = feed.os_of(&d.id).unwrap_or_default();
    DevserverEntry {
        id: d.id.clone(),
        // A row stored with its bearer in the URL (typed that way, or saved by
        // an older build) must not carry it onto the launcher wire, where the
        // token is write-only and reported only as `has_token`.
        url: display_devserver_url(&d.url),
        host,
        port,
        label: d.label.clone(),
        script: d.script.clone(),
        has_token: d.token_stored || !d.token.trim().is_empty(),
        status: if conns.is_connected(&d.id) {
            // The connection record exists, but if this devserver's window/color
            // feed sockets have gone down (the post-sleep half-open zombie, N
            // consecutive feed reconnect failures) report Unreachable instead of
            // a green Connected that the fresh-TCP workspace poll would otherwise
            // keep lit over a dead feed.
            if feed.is_unreachable(&d.id) {
                DevserverStatus::Unreachable
            } else {
                DevserverStatus::Connected
            }
        } else if connecting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&d.id)
        {
            DevserverStatus::Connecting
        } else {
            DevserverStatus::Disconnected
        },
        // Sign-in waits are gateway-level; a persisted row never waits, and
        // the key stays on the wire so the launcher parses it unconditionally.
        pending_signin: false,
        // The connected library id, learned from the live window feed (`None`
        // until this devserver is connected with >= 1 window). `pane_color` matches
        // a devserver window's `library_id` against this (in the feed) to resolve
        // its colour; the entry carries no colour (each library's colour is on
        // its own host).
        library_id: feed.library_id_of(&d.id),
        // Whether the control terminal auto-hides on connect success.
        auto_hide_control: d.auto_hide_control,
        // The launcher's machine icon + tooltip, from the devserver's self-report.
        os,
        pretty_name,
        // Plain configured rows carry no gateway provenance; gateway-roster
        // rows are synthesized with these set, not read from persisted config.
        gateway_id: None,
        gateway_url: String::new(),
        shared: false,
        native_trust_required: false,
        rows_hidden: rows_hidden(&d.id, conns, feed),
        connection_health: connection_health(&d.id, conns, feed),
    }
}

/// A devserver URL without its `?t=` bearer, for storage and for every
/// CLI-facing listing: the bearer lives in the platform store, reported on
/// the wire only as `has_token`, and a URL the CLI registered as
/// `http://host:port/?t=...` must not echo that token back through `chan
/// devserver ls` or a refusal that lists candidates. Other query parameters,
/// the path and the fragment are kept. A parameter is `t` as
/// [`url::Url::query_pairs`] reads it ([`is_token_pair`]), and a `?` inside
/// the fragment starts no query.
pub(crate) fn display_devserver_url(url: &str) -> String {
    let trimmed = url.trim();
    let (rest, fragment) = match trimmed.split_once('#') {
        Some((rest, f)) => (rest, Some(f)),
        None => (trimmed, None),
    };
    let Some((base, query)) = rest.split_once('?') else {
        return trimmed.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && !is_token_pair(pair))
        .collect();
    let mut out = base.to_string();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// The identity devserver `add` dedupes on: scheme + dial host + port.
/// Query and path are excluded on purpose: a stored URL may carry a `?t=`
/// bearer that a later register of the same endpoint omits, and the two
/// spellings still name one server.
pub(crate) fn endpoint_key(url: &str) -> Option<(String, String, u16)> {
    let (host, port) = parse_devserver_url(url).ok()?;
    let scheme = url.trim().split("://").next()?.to_ascii_lowercase();
    Some((scheme, host, port))
}

/// Whether one `&`-separated query pair is the `t` parameter: its key
/// decoded as [`url::Url::query_pairs`] decodes it, so `%74=` is `t` too and
/// the parameter [`url_token`] adopts is the one the address drops. URL
/// parsing drops every ASCII tab and newline before it reads the query, so
/// `\tt=` is `t` too.
fn is_token_pair(pair: &str) -> bool {
    let pair: String = pair
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    url::form_urlencoded::parse(pair.as_bytes())
        .next()
        .is_some_and(|(key, _)| key == "t")
}

/// Whether `url` carries a `t` query parameter, as [`display_devserver_url`]
/// recognizes and drops it.
fn url_carries_token(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed.split_once('#').map_or(trimmed, |(rest, _)| rest);
    let Some((_, query)) = rest.split_once('?') else {
        return false;
    };
    query.split('&').any(is_token_pair)
}

/// The trimmed value of the first `t` query parameter of `url` that is not
/// blank, so a blank `t` ahead of the real one does not hide it.
fn url_token(url: &str) -> Option<String> {
    url::Url::parse(url.trim())
        .ok()?
        .query_pairs()
        .find_map(|(key, value)| {
            (key == "t")
                .then(|| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
}

/// Split a normalized devserver address into the URL to store, without any
/// `t` query parameter, and that parameter's value: the bearer belongs in the
/// platform store, never in the config file.
fn split_url_token(url: &str) -> (String, Option<String>) {
    if !url_carries_token(url) {
        return (url.to_string(), None);
    }
    (display_devserver_url(url), url_token(url))
}

/// The token an add or update pastes: a non-blank `token` field wins, else
/// the address's own `t` unless the caller asks to clear the token.
fn pasted_token(input: &DevserverInput, address_token: Option<String>) -> Option<String> {
    input
        .token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .or_else(|| address_token.filter(|_| !input.clear_token))
}

/// Run a platform store call from a registry method. The registry is sync and
/// its callers run on the runtime's workers, while a store call can block for
/// seconds (Android's Keystore), so on a multi-thread runtime the worker hands
/// its other tasks off first. `block_in_place` panics on a current-thread
/// runtime, and a thread outside any runtime has nothing to hand off, so both
/// call `f` directly.
fn store_io<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// Drop a token stored for a row that did not land in the config, so the
/// platform store keeps no orphan. Best effort: the caller reports its own
/// failure.
fn clear_unsaved_token(id: &str) {
    if let Err(error) = store_io(|| crate::auth::clear_direct_token(id)) {
        tracing::warn!(devserver = %id, %error, "clearing the token of an unsaved devserver row failed");
    }
}

/// The mint of a new devserver row id. Tests can name the next one, so they
/// can inject a platform store failure for a row before `add` creates it.
fn new_devserver_id() -> String {
    #[cfg(test)]
    if let Some(id) = NEXT_DEVSERVER_ID.with(|next| next.borrow_mut().take()) {
        return id;
    }
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
thread_local! {
    static NEXT_DEVSERVER_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Make the next `add` on this thread that creates a row give it `id`.
#[cfg(test)]
pub(crate) fn name_next_devserver_id_for_test(id: &str) {
    NEXT_DEVSERVER_ID.with(|next| *next.borrow_mut() = Some(id.to_string()));
}

/// A row whose token the config file still holds, as the migration read it.
struct LegacyToken {
    id: String,
    token: String,
    url: String,
    /// The secret to move: the legacy `token`, else the address's `t`. None
    /// for a row already flagged, whose platform store entry is newer than
    /// anything the file still holds, and for a row whose leftovers are blank.
    secret: Option<String>,
}

/// Move every direct devserver token the config file still holds, in the
/// legacy `token` field or as a `t` in the stored address, into the platform
/// store, then drop it from the file. Boot runs it once the platform store
/// exists and before anything reads or saves the config. A row whose store
/// write fails keeps its token in the file, so a connect still finds it, and
/// the next start tries again; a store write that a crash kept from its save
/// is written again with the same value. A flagged row's leftovers, and blank
/// ones, are dropped from the file without a store call. Returns the rows
/// moved.
pub(crate) fn migrate_direct_tokens(store: &Mutex<ConfigStore>) -> io::Result<usize> {
    let found: Vec<LegacyToken> = {
        let store = store.lock().unwrap();
        store
            .get()?
            .devservers
            .into_iter()
            .filter_map(|d| {
                let legacy = d.token.trim();
                let secret = if d.token_stored {
                    None
                } else if legacy.is_empty() {
                    url_token(&d.url)
                } else {
                    Some(legacy.to_string())
                };
                if secret.is_none() && d.token.is_empty() && !url_carries_token(&d.url) {
                    return None;
                }
                Some(LegacyToken {
                    id: d.id,
                    token: d.token,
                    url: d.url,
                    secret,
                })
            })
            .collect()
    };
    if found.is_empty() {
        return Ok(0);
    }
    let mut stored = HashSet::new();
    for row in &found {
        let Some(secret) = row.secret.as_deref() else {
            continue;
        };
        match crate::auth::store_direct_token(&row.id, secret) {
            Ok(()) => {
                stored.insert(row.id.as_str());
            }
            Err(error) => {
                tracing::warn!(devserver = %row.id, %error, "moving a devserver token into the platform store failed; the config keeps it until a later start");
            }
        }
    }
    let mut store = store.lock().unwrap();
    let mut cfg = store.get()?;
    let mut migrated = 0;
    let mut changed = false;
    for d in &mut cfg.devservers {
        let Some(row) = found.iter().find(|row| row.id == d.id) else {
            continue;
        };
        if d.token != row.token || d.url != row.url {
            continue;
        }
        if stored.contains(d.id.as_str()) {
            d.token.clear();
            d.token_stored = true;
            d.url = split_url_token(&d.url).0;
            migrated += 1;
            changed = true;
        } else if row.secret.is_none() {
            // Nothing here is the only copy of a secret: the platform store
            // already holds this row's token, or what is left is blank.
            d.token.clear();
            d.url = split_url_token(&d.url).0;
            changed = true;
        }
    }
    if changed {
        store.save(&cfg)?;
    }
    if migrated > 0 {
        tracing::info!(migrated, "moved devserver tokens into the platform store");
    }
    Ok(migrated)
}

impl DevserverRegistry for DevserverConfigRegistry {
    fn list(&self) -> Vec<DevserverEntry> {
        // Infallible by contract (mirrors the window feed): a read error
        // surfaces as an empty list, not a 500. Persisted rows first, then
        // one synthesized row per rostered gateway devserver - derived
        // deterministically from the config rows + the roster cache, so
        // repeated lists agree while nothing changed.
        let store = self.store.lock().unwrap();
        store
            .get()
            .map(|cfg| {
                let mut rows: Vec<DevserverEntry> = cfg
                    .devservers
                    .iter()
                    .map(|d| entry_from_devserver(d, &self.conns, &self.connecting, &self.feed))
                    .collect();
                for g in &cfg.gateways {
                    rows.extend(self.gateway_manager.roster(&g.id).iter().map(|r| {
                        entry_from_roster_row(g, r, &self.conns, &self.connecting, &self.feed)
                    }));
                }
                rows
            })
            .unwrap_or_default()
    }

    // `add`, `update` and `remove` hold `writes` throughout and take the store
    // lock twice: once to read and decide, then, after any platform store
    // call made without it, again to apply the change to a fresh read of the
    // row by id and save.
    fn add(&self, input: DevserverInput) -> Result<DevserverEntry, String> {
        let (url, address_token) = split_url_token(&devserver_url(&input)?);
        let token = pasted_token(&input, address_token);
        let _writes = self.writes.lock().unwrap();
        // Adding an endpoint that is already registered updates the row in
        // place instead of growing a twin: label, script, and token land on
        // the existing id, so `chan devserver register` is idempotent and a
        // URL/label target stays resolvable. `auto_hide_control` is left
        // alone on a merge -- it is a dialog choice about the stored row,
        // and the register handoff never carries a meaningful value for it.
        let existing = {
            let store = self.store.lock().unwrap();
            let cfg = store.get().map_err(|e| e.to_string())?;
            let key = endpoint_key(&url);
            cfg.devservers
                .iter()
                .find(|d| key.is_some() && endpoint_key(&d.url) == key)
                .map(|d| d.id.clone())
        };
        let Some(id) = existing else {
            return self.add_row(url, input, token);
        };
        // A merge without a token keeps the row's token where it is.
        if let Some(token) = &token {
            store_io(|| crate::auth::store_direct_token(&id, token))?;
        }
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        let Some(row) = cfg.devservers.iter_mut().find(|d| d.id == id) else {
            // The row went while its token was stored: that token belongs to
            // no row now.
            drop(store);
            if token.is_some() {
                clear_unsaved_token(&id);
            }
            return Err(format!(
                "devserver {id} was removed while it was being saved"
            ));
        };
        if let Some(label) = input.label {
            row.label = label;
        }
        if let Some(script) = input.script {
            row.script = script;
        }
        // The stored address keeps a `t` only while it is the only copy of
        // the row's token: an unmigrated row merged without a new one. Any
        // other `t` is a stale secret left in the file in clear.
        if token.is_some()
            || row.token_stored
            || !row.token.trim().is_empty()
            || url_token(&row.url).is_none()
        {
            row.url = split_url_token(&row.url).0;
        }
        if token.is_some() {
            row.token.clear();
            row.token_stored = true;
        }
        let entry = entry_from_devserver(row, &self.conns, &self.connecting, &self.feed);
        store.save(&cfg).map_err(|e| e.to_string())?;
        Ok(entry)
    }

    fn update(&self, id: &str, input: DevserverInput) -> Result<Option<DevserverEntry>, String> {
        // Synthesized gateway rows carry no local config to edit; they are
        // not in the persisted vec, so the lookup below misses and the
        // route layer answers 404. Same for remove.
        let (url, address_token) = split_url_token(&devserver_url(&input)?);
        let token = pasted_token(&input, address_token);
        let origin = direct_origin_of(&url);
        let _writes = self.writes.lock().unwrap();
        let origin_moved = {
            let store = self.store.lock().unwrap();
            let cfg = store.get().map_err(|e| e.to_string())?;
            let Some(ds) = cfg.devservers.iter().find(|d| d.id == id) else {
                return Ok(None);
            };
            direct_origin_of(&ds.url) != origin
        };
        // Token is write-only: the edit form can't echo the stored secret, so
        // blank/absent means keep while the address keeps its origin. An edit
        // that moves the origin clears it instead, since the token belongs to
        // the old devserver and must not be sent to whatever answers the new
        // address. `clear_token` is the explicit removal path; a pasted
        // replacement token wins over both. The platform store changes first,
        // so a store failure leaves the config as it was. `stored` is the
        // row's new `token_stored`, or None to leave its token as it is.
        let stored = if let Some(token) = &token {
            store_io(|| crate::auth::store_direct_token(id, token))?;
            Some(true)
        } else if input.clear_token || origin_moved {
            store_io(|| crate::auth::clear_direct_token(id))?;
            Some(false)
        } else {
            None
        };
        // A token stored for another origin must not stay where a connect to
        // the row's old address finds it: it goes unless the file shows the
        // row at its new origin.
        let moved_token = origin_moved && stored == Some(true);
        let mut store = self.store.lock().unwrap();
        let mut cfg = match store.get() {
            Ok(cfg) => cfg,
            Err(error) => {
                drop(store);
                if moved_token {
                    clear_unsaved_token(id);
                }
                return Err(error.to_string());
            }
        };
        let Some(ds) = cfg.devservers.iter_mut().find(|d| d.id == id) else {
            // The row went while its token was stored: that token belongs to
            // no row now.
            drop(store);
            if stored == Some(true) {
                clear_unsaved_token(id);
            }
            return Ok(None);
        };
        ds.url = url;
        // label/script are full-replace (None/empty clears, which the display
        // path reads as "derive the label from the URL host" / "no script").
        ds.label = input.label.unwrap_or_default();
        ds.script = input.script.unwrap_or_default();
        // The auto-hide flag is full-replace like label/script (the edit form resubmits it).
        ds.auto_hide_control = input.auto_hide_control;
        if let Some(stored) = stored {
            ds.token.clear();
            ds.token_stored = stored;
        }
        let row = ds.clone();
        if let Err(error) = store.save(&cfg) {
            let published = origin_moved
                && store.get().is_ok_and(|cfg| {
                    cfg.devservers
                        .iter()
                        .any(|d| d.id == id && direct_origin_of(&d.url) == origin)
                });
            drop(store);
            if moved_token && !published {
                clear_unsaved_token(id);
            }
            drop(_writes);
            if published {
                if let Some(hook) = self.on_remove.get() {
                    std::mem::drop(hook(id));
                }
            }
            return Err(error.to_string());
        }
        // A moved origin retires the old devserver's connection as a remove
        // does, with the store and write locks released first. The answer
        // describes the row after that, so it never reports the old
        // connection for the new address.
        drop(store);
        drop(_writes);
        if let Some(hook) = self.on_remove.get().filter(|_| origin_moved) {
            std::mem::drop(hook(id));
        }
        Ok(Some(entry_from_devserver(
            &row,
            &self.conns,
            &self.connecting,
            &self.feed,
        )))
    }

    fn remove(&self, id: &str) -> Result<bool, String> {
        let removed = {
            let _writes = self.writes.lock().unwrap();
            let exists = {
                let store = self.store.lock().unwrap();
                let cfg = store.get().map_err(|e| e.to_string())?;
                cfg.devservers.iter().any(|d| d.id == id)
            };
            if !exists {
                return Ok(false);
            }
            // The token goes first: a row whose token cannot be cleared stays,
            // so the person can retry rather than leave an orphan behind.
            store_io(|| crate::auth::clear_direct_token(id))?;
            let mut store = self.store.lock().unwrap();
            let mut cfg = store.get().map_err(|e| e.to_string())?;
            let before = cfg.devservers.len();
            cfg.devservers.retain(|d| d.id != id);
            if cfg.devservers.len() == before {
                return Ok(false);
            }
            match store.save(&cfg) {
                Ok(()) => Ok(true),
                // A save can fail after its rename dropped the row from the
                // file (a directory sync or permission error). A row a
                // readback shows gone still gets its teardown below, so no
                // live connection outlasts it; an unreadable file shows
                // nothing and gets none.
                Err(error)
                    if store
                        .get()
                        .is_ok_and(|cfg| !cfg.devservers.iter().any(|d| d.id == id)) =>
                {
                    Err(error.to_string())
                }
                Err(error) => return Err(error.to_string()),
            }
        };
        // Row dropped: reap any live connection/windows so the HTTP DELETE
        // matches the Tauri command's teardown. The store lock and `writes`
        // are released above first -- the teardown locks the other AppState
        // maps, never the store. A no-op when the devserver wasn't connected.
        if let Some(hook) = self.on_remove.get() {
            std::mem::drop(hook(id));
        }
        removed
    }
}

/// Normalize a gateway URL to its origin: scheme + host [+ non-default
/// port], path/query/fragment dropped. Rejects non-http(s) schemes and
/// hostless URLs; everything after the origin is user noise (a pasted
/// consent-page URL still yields the right gateway).
pub fn normalize_gateway_url(raw: &str) -> Result<String, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|e| format!("invalid gateway URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("gateway URL must be http(s)".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("gateway URL needs a host".to_string());
    }
    Ok(parsed.origin().ascii_serialization())
}

/// Mint a gateway id: `gw-` + 8 lowercase hex chars from the OS CSPRNG.
/// Callers dedup against the config's existing ids (four random bytes make
/// startup-collisions astronomically unlikely, but a config file is
/// forever).
fn mint_gateway_id() -> Result<String, String> {
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).map_err(|e| format!("CSPRNG unavailable: {e}"))?;
    Ok(format!(
        "gw-{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3]
    ))
}

fn mint_unused_gateway_id(existing: &[Gateway]) -> Result<String, String> {
    loop {
        let id = mint_gateway_id()?;
        if !existing.iter().any(|g| g.id == id) {
            return Ok(id);
        }
    }
}

/// Side effect run after a gateway row is removed via the registry's
/// [`remove`](chan_server::GatewayRegistry::remove) (the HTTP `DELETE`
/// path), so that path runs the same cascade the Tauri command does (stop
/// the roster poll, tear down rostered connections, drop the roster rows).
/// Set once, after the Tauri `AppHandle` exists, via the shared
/// [`OnceLock`] cell -- mirror of [`DevserverRemoveHook`]. A no-op when the
/// gateway wasn't connected.
pub type GatewayRemoveHook = Arc<dyn Fn(&str) + Send + Sync>;

/// chan-desktop's [`GatewayRegistry`]
/// implementation -- the bridge the launcher's `/api/library/gateways`
/// routes reach through `WorkspaceHost::gateway_registry`. Wraps the SHARED
/// [`ConfigStore`] handle like [`DevserverConfigRegistry`], so gateway CRUD
/// serializes through the same lock as every other config write.
///
/// The volatile [`GatewayEntry`] fields
/// (`status`, `pending_signin`, `devserver_count`, `last_error`) project
/// from the gateway manager's runtime map.
pub struct GatewayConfigRegistry {
    store: Arc<Mutex<ConfigStore>>,
    /// Filled (once the `AppHandle` exists) with the cascade teardown;
    /// `remove` fires it after dropping a row. Empty until then (and on
    /// surfaces without live connections) -- `remove` then only drops the
    /// config row.
    on_remove: Arc<OnceLock<GatewayRemoveHook>>,
    /// The live runtime map (shared with `AppState.gateway_manager`), so
    /// `list` reports each row's connection state; a gateway without a
    /// runtime renders the disconnected defaults.
    manager: Arc<crate::gateway::GatewayManager>,
}

impl GatewayConfigRegistry {
    pub fn new(
        store: Arc<Mutex<ConfigStore>>,
        on_remove: Arc<OnceLock<GatewayRemoveHook>>,
        manager: Arc<crate::gateway::GatewayManager>,
    ) -> Self {
        Self {
            store,
            on_remove,
            manager,
        }
    }
}

fn entry_from_gateway(
    g: &Gateway,
    view: Option<crate::gateway::GatewayRuntimeView>,
    fabric: Option<&crate::wireguard::Fabric>,
) -> GatewayEntry {
    let view = view.unwrap_or_default();
    let file = g.wireguard.as_deref();
    let (wireguard_status, wireguard_ingresses, wireguard_refusal) =
        fabric.map(|fabric| fabric.view(&g.id)).unwrap_or_default();
    GatewayEntry {
        id: g.id.clone(),
        url: g.url.clone(),
        label: g.label.clone(),
        enabled: g.enabled,
        status: view.status,
        pending_signin: view.pending_signin,
        devserver_count: view.devserver_count,
        // A row whose file was refused has no runtime to carry the reason,
        // so the projection carries it until a connect sets its own; so
        // does every row with a file while the proxy could not bind.
        last_error: view.last_error.or(wireguard_refusal),
        wireguard: file.map(|path| path.display().to_string()),
        wireguard_status,
        wireguard_ingresses,
        wireguard_public_key: g.wireguard_public_key.clone(),
        wireguard_enrolled: g.wireguard_pending_enrollment.is_none()
            && g.wireguard_public_key.is_some()
            && g.wireguard_enrolled_key == g.wireguard_public_key,
    }
}

/// The WireGuard file of an add or update payload: absent or blank is none;
/// otherwise an absolute path, or one under `~/` as a form is typed, that
/// the shared reader accepts now. Reading it here refuses a bad file where
/// the launcher can show the reader's message, rather than at the next
/// start; the message names the path, the line and the key, never a value.
pub(crate) fn validate_wireguard_file(raw: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let path = match raw.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()
            .ok_or_else(|| "WireGuard: no home directory to resolve ~ against".to_string())?
            .join(rest),
        None => PathBuf::from(raw),
    };
    if !path.is_absolute() {
        return Err(format!("WireGuard: the file path must be absolute: {raw}"));
    }
    chan_wireguard::config::read_file(&path).map_err(|e| format!("WireGuard: {e}"))?;
    Ok(Some(path))
}

impl GatewayRegistry for GatewayConfigRegistry {
    fn list(&self) -> Vec<GatewayEntry> {
        // Infallible by contract (mirrors the devserver list): a read error
        // surfaces as an empty list, not a 500.
        let store = self.store.lock().unwrap();
        store
            .get()
            .map(|cfg| {
                cfg.gateways
                    .iter()
                    .map(|g| {
                        entry_from_gateway(
                            g,
                            self.manager.view(&g.id),
                            self.manager.fabric.get().map(Arc::as_ref),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn add(&self, input: GatewayInput) -> Result<GatewayEntry, String> {
        let url = normalize_gateway_url(&input.url)?;
        let wireguard = validate_wireguard_file(input.wireguard.as_deref())?;
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        if cfg.gateways.iter().any(|g| g.url == url) {
            return Err(format!("gateway already configured: {url}"));
        }
        let mut gw = Gateway {
            id: mint_unused_gateway_id(&cfg.gateways)?,
            url,
            label: input.label.unwrap_or_default().trim().to_string(),
            enabled: true,
            added_at: now_millis(),
            native_trust: Vec::new(),
            wireguard,
            wireguard_public_key: None,
            wireguard_key_file: None,
            wireguard_pending_enrollment: None,
            wireguard_enrolled_key: None,
            wireguard_enrollment: None,
            wireguard_cleanup: None,
            wireguard_protection: Default::default(),
            wireguard_hosts: Vec::new(),
        };
        let prepared = crate::wireguard::prepare(&gw);
        prepared.validate()?;
        gw.wireguard_protection = prepared.protection.clone();
        cfg.gateways.push(gw.clone());
        store.save(&cfg).map_err(|e| e.to_string())?;
        if let Some(fabric) = self.manager.fabric.get() {
            fabric.reconcile(&gw, prepared)?;
        }
        Ok(entry_from_gateway(&gw, None, None))
    }

    fn update(&self, id: &str, input: GatewayInput) -> Result<Option<GatewayEntry>, String> {
        let wireguard = validate_wireguard_file(input.wireguard.as_deref())?;
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        let Some(gw) = cfg.gateways.iter_mut().find(|g| g.id == id) else {
            return Ok(None);
        };
        // The URL is the gateway's identity (the keyring PAT and the
        // synthesized row ids key off it), so update refuses a different
        // origin; an empty url means keep. Changing the origin is a
        // remove + re-add.
        if !input.url.trim().is_empty() && normalize_gateway_url(&input.url)? != gw.url {
            return Err("gateway URL is immutable; remove and re-add to change it".to_string());
        }
        // Label is full-replace: empty clears, and the badge derives from
        // the URL host again.
        gw.label = input.label.unwrap_or_default().trim().to_string();
        // The file is full-replace like the label, and the fabric follows
        // it once the row is saved.
        let previous = std::mem::replace(&mut gw.wireguard, wireguard);
        // A changed manual file replaces the enrolled parameters and map.
        // An unchanged empty field preserves an enrollment without a file.
        // Clearing a file also clears its enrolled key marker.
        if gw.wireguard != previous {
            gw.wireguard_hosts.clear();
            gw.wireguard_enrollment = None;
            if gw.wireguard.is_none() {
                gw.wireguard_enrolled_key = None;
            }
        }
        let prepared = crate::wireguard::prepare(gw);
        prepared.validate()?;
        gw.wireguard_protection = prepared.protection.clone();
        let gw = gw.clone();
        store.save(&cfg).map_err(|e| e.to_string())?;
        let reconciled = if let Some(fabric) = self.manager.fabric.get() {
            self.manager
                .invalidate_transport(id, fabric.route_change(id, &prepared, gw.enabled));
            fabric.reconcile(&gw, prepared)?;
            true
        } else {
            false
        };
        if previous.as_deref() != gw.wireguard.as_deref() {
            self.manager.clear_discovery_error(id);
        }
        let entry = entry_from_gateway(
            &gw,
            self.manager.view(id),
            self.manager.fabric.get().map(Arc::as_ref),
        );
        // Release the config store before notifying transport_reconciled so
        // recovery listeners never acquire recovery_event_lock under store.
        drop(store);
        if reconciled {
            self.manager.notify_transport_reconciled(id);
        }
        Ok(Some(entry))
    }

    fn remove(&self, id: &str) -> Result<bool, String> {
        let (keys, removed, owned) = {
            let mut store = self.store.lock().unwrap();
            let mut cfg = store.get().map_err(|e| e.to_string())?;
            let removed = cfg.gateways.iter().find(|g| g.id == id).cloned();
            let keys = store.wireguard_dir();
            let owned = removed
                .as_ref()
                .map(|row| owned_gateway_keys(&keys, row))
                .unwrap_or_default();
            let before = cfg.gateways.len();
            cfg.gateways.retain(|g| g.id != id);
            if cfg.gateways.len() == before {
                return Ok(false);
            }
            store.save(&cfg).map_err(|e| e.to_string())?;
            if let Some(fabric) = self.manager.fabric.get() {
                fabric.deny(id)?;
            }
            if self
                .manager
                .fabric
                .get()
                .is_some_and(|fabric| fabric.is_configured(id))
            {
                self.manager
                    .invalidate_transport(id, crate::wireguard::RouteChange::PolicyChanged);
            }
            (keys, removed.expect("removed row existed"), owned)
        };
        // Row dropped: run the cascade so the HTTP DELETE matches the Tauri
        // command's teardown. Release the store first: every cascade takes it
        // before locking gateway state.
        if let Some(hook) = self.on_remove.get() {
            hook(id);
        }
        let store = self.store.lock().unwrap();
        if let Ok(config) = store.get() {
            for key in owned {
                if removed.wireguard.as_ref() != Some(&key.path)
                    && !key_referenced(&config, &keys, &key.path)
                {
                    if let Err(error) = crate::wireguard_keys::remove_owned(&keys, id, &key) {
                        tracing::warn!(gateway = %id, %error, "removing the gateway's WireGuard key failed");
                    }
                }
            }
        }
        Ok(true)
    }
}

/// Select a new immutable key only after discovery and platform capability
/// permit mobile enrollment. A failed save never overwrites an enrolled key.
pub(crate) async fn generate_wireguard_key(
    store: &Arc<Mutex<ConfigStore>>,
    manager: &crate::gateway::GatewayManager,
    id: &str,
) -> Result<WireguardKeyOutcome, String> {
    let url = {
        let cfg = store.lock().unwrap().get().map_err(|e| e.to_string())?;
        match cfg.gateways.iter().find(|g| g.id == id) {
            Some(gw) => gw.url.clone(),
            None => return Ok(WireguardKeyOutcome::NotFound),
        }
    };
    let discovery = crate::devserver::discover_gateway(&url)
        .await
        .map_err(|e| format!("gateway discovery failed: {e}"))?;
    if !discovery
        .wireguard
        .as_ref()
        .is_some_and(|entry| entry.mobile_enrollment)
    {
        return Ok(WireguardKeyOutcome::NotOffered);
    }
    manager
        .fabric
        .get()
        .ok_or("WireGuard: transport is unavailable")?
        .capability()?;
    let mut guard = store.lock().unwrap();
    let mut cfg = guard.get().map_err(|e| e.to_string())?;
    let Some(gw) = cfg.gateways.iter_mut().find(|g| g.id == id) else {
        return Ok(WireguardKeyOutcome::NotFound);
    };
    let dir = guard.wireguard_dir();
    let previous = owned_gateway_keys(&dir, gw);
    let generated = crate::wireguard_keys::generate(&dir, id)?;
    crate::wireguard_keys::exclude_from_backup(&dir);
    gw.wireguard_public_key = Some(generated.public_key.clone());
    gw.wireguard_key_file = Some(generated.path.clone());
    let gw = gw.clone();
    if let Err(error) = guard.save(&cfg) {
        // Atomic publication may have happened before a directory-sync or
        // permission error. An unreadable store cannot justify deletion.
        let uncertain = match guard.get() {
            Ok(actual) if !key_referenced(&actual, &dir, &generated.path) => {
                let _ = crate::wireguard_keys::remove_owned(&dir, id, &generated);
                false
            }
            Ok(_) | Err(_) => true,
        };
        if uncertain {
            if let Some(fabric) = manager.fabric.get() {
                let _ = fabric.deny(id);
                manager.invalidate_transport(id, crate::wireguard::RouteChange::PolicyChanged);
            }
        }
        return Err(error.to_string());
    }
    let reconciled = if let Some(fabric) = manager.fabric.get() {
        let prepared = crate::wireguard::prepare(&gw);
        manager.invalidate_transport(id, fabric.route_change(id, &prepared, gw.enabled));
        fabric.reconcile(&gw, prepared)?;
        true
    } else {
        false
    };
    for key in previous {
        if !key_referenced(&cfg, &dir, &key.path) {
            if let Err(error) = crate::wireguard_keys::remove_owned(&dir, id, &key) {
                tracing::warn!(gateway = %id, %error, "removing an unreferenced WireGuard key failed");
            }
        }
    }
    // Release the config store before notifying transport_reconciled so
    // recovery listeners never acquire recovery_event_lock under store.
    drop(guard);
    if reconciled {
        manager.notify_transport_reconciled(id);
    }
    tracing::info!(gateway = %id, "gateway WireGuard key generated");
    Ok(WireguardKeyOutcome::Generated(Box::new(
        entry_from_gateway(&gw, manager.view(id), manager.fabric.get().map(Arc::as_ref)),
    )))
}

fn owned_gateway_keys(dir: &Path, gateway: &Gateway) -> Vec<crate::wireguard_keys::GeneratedKey> {
    let mut owned = Vec::new();
    if let (Some(public), Ok(path)) = (
        &gateway.wireguard_public_key,
        crate::wireguard_keys::selected_path(dir, gateway),
    ) {
        if let Some(key) = crate::wireguard_keys::capture_owned(dir, &gateway.id, &path, public) {
            owned.push(key);
        }
    }
    if let (Some(enrollment), Some(public)) = (
        &gateway.wireguard_enrollment,
        &gateway.wireguard_enrolled_key,
    ) {
        if let Some(key) =
            crate::wireguard_keys::capture_owned(dir, &gateway.id, &enrollment.key_file, public)
        {
            owned.push(key);
        }
    }
    owned
}

fn key_referenced(cfg: &Config, dir: &Path, path: &Path) -> bool {
    cfg.gateways.iter().any(|gateway| {
        gateway.wireguard.as_deref() == Some(path)
            || crate::wireguard_keys::selected_path(dir, gateway)
                .is_ok_and(|selected| selected == path)
            || gateway
                .wireguard_enrollment
                .as_ref()
                .is_some_and(|enrollment| enrollment.key_file == path)
    })
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// chan-desktop keeps its config under `~/.chan/desktop/` -- the same
/// `~/.chan` home as the CLI registry (`config.toml`), not a separate
/// OS app-data directory. On Windows that resolves to
/// `%USERPROFILE%\.chan\desktop\config.json`.
fn config_path() -> io::Result<PathBuf> {
    Ok(chan_workspace::paths::config_dir()
        .join("desktop")
        .join("config.json"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn client_session_name_defaults_to_empty() {
        let missing: super::Config = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.client_session_name, "");
        assert_eq!(super::Config::default().client_session_name, "");
        assert_eq!(
            serde_json::to_value(missing).unwrap()["client_session_name"],
            ""
        );
    }

    #[test]
    fn client_session_name_round_trips_through_unrelated_saves() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = super::ConfigStore::at_path(dir.path().join("config.json"));
        let cfg: super::Config = serde_json::from_value(serde_json::json!({
            "client_session_name": "  Work & home  "
        }))
        .unwrap();
        store.save(&cfg).unwrap();
        store.save_embedded_port_if_absent(8787).unwrap();
        let read = serde_json::to_value(store.get().unwrap()).unwrap();
        assert_eq!(read["client_session_name"], "  Work & home  ");
        assert_eq!(read["embedded_port"], 8787);
    }

    #[test]
    fn display_devserver_url_drops_only_the_bearer() {
        use super::display_devserver_url;
        assert_eq!(
            display_devserver_url("http://127.0.0.1:8787/?t=tok_abc"),
            "http://127.0.0.1:8787/"
        );
        assert_eq!(
            display_devserver_url("https://box.example.com:8787/?t=tok&x=1#f"),
            "https://box.example.com:8787/?x=1#f"
        );
        assert_eq!(
            display_devserver_url("http://127.0.0.1:8787"),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            display_devserver_url(" http://127.0.0.1:8787/?token=keep "),
            "http://127.0.0.1:8787/?token=keep"
        );
    }

    use super::*;
    use chan_server::GatewayStatus;

    fn empty_connecting() -> Arc<Mutex<HashSet<String>>> {
        Arc::new(Mutex::new(HashSet::new()))
    }

    #[test]
    fn config_loads_and_drops_unknown_outbound_and_window_config_rows() {
        let raw = r##"{
            "outbound": [{
                "id": "remote-1",
                "url": "http://127.0.0.1:4000/?t=abc",
                "label": "old remote",
                "added_at": 42
            }],
            "window_configs": [{
                "key": "workspace-old-1",
                "zoom_level": 1.25,
                "url_hash": "#history"
            }],
            "local_color": "#123456"
        }"##;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, raw).unwrap();
        let mut store = ConfigStore::at_path(path.clone());
        let cfg = store.get().expect("load config with unknown rows");
        assert_eq!(cfg.local_color.as_deref(), Some("#123456"));
        store.save(&cfg).unwrap();
        let saved = std::fs::read_to_string(path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert!(value.get("outbound").is_none());
        assert!(value.get("window_configs").is_none());
    }

    #[test]
    fn config_defaults_devservers_empty() {
        let cfg = Config::default();
        assert!(cfg.devservers.is_empty());
    }

    #[test]
    fn config_loads_without_devservers_field() {
        // A config.json that predates devservers must still load: serde
        // reads the missing key as the empty set so the load never fails
        // and drops the rest of the config.
        let raw = r#"{}"#;
        let cfg: Config = serde_json::from_str(raw).expect("load without devservers");
        assert!(cfg.devservers.is_empty());
    }

    #[test]
    fn config_devservers_round_trip() {
        let cfg = Config {
            devservers: vec![Devserver {
                id: "ds-1".into(),
                url: "http://127.0.0.1:8787".into(),
                script: "ssh box -L 8787:localhost:8787 chan devserver".into(),
                label: "lab box".into(),
                token: "tok_secret".into(),
                token_stored: true,
                added_at: 42,
                auto_hide_control: true,
                gateway_owner: Some("alice".into()),
                gateway_devserver_id: Some("a".repeat(64)),
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).expect("serialize");
        let back: Config = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.devservers, cfg.devservers);
    }

    #[test]
    fn embedded_port_defaults_and_survives_shared_config_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(path)));
        assert_eq!(store.lock().unwrap().get().unwrap().embedded_port, None);
        store
            .lock()
            .unwrap()
            .save_embedded_port_if_absent(43210)
            .unwrap();
        let theme = LocalThemeConfig::new(Arc::clone(&store));
        chan_server::LocalThemeStore::set(&theme, Some("dark".into())).unwrap();
        let config = store.lock().unwrap().get().unwrap();
        assert_eq!(config.embedded_port, Some(43210));
        assert_eq!(config.launcher_theme.as_deref(), Some("dark"));
        drop(config);
        store
            .lock()
            .unwrap()
            .save_embedded_port_if_absent(43211)
            .unwrap();
        assert_eq!(
            store.lock().unwrap().get().unwrap().embedded_port,
            Some(43210)
        );
    }

    #[test]
    fn port_draws_stay_in_their_range_and_the_ranges_are_apart() {
        assert!(TUNNEL_PICK_PORTS.end() < LAUNCHER_PORTS.start());
        let small = 10..=11;
        let drawn: std::collections::HashSet<u16> =
            (0..200).map(|_| draw_port(&small).unwrap()).collect();
        assert_eq!(drawn, [10, 11].into_iter().collect());
        for range in [TUNNEL_PICK_PORTS, LAUNCHER_PORTS] {
            for _ in 0..1000 {
                assert!(range.contains(&draw_port(&range).unwrap()));
            }
        }
    }

    #[test]
    fn tunnel_ports_in_the_launchers_range_are_kept_for_good_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut seeded: Vec<u16> = (50000..).take(MAX_TUNNEL_PORTS - 1).collect();
        let mut listed: Vec<serde_json::Value> =
            seeded.iter().map(|port| serde_json::json!(port)).collect();
        listed.extend([
            serde_json::json!("bad"),
            serde_json::json!(70000),
            serde_json::json!(0),
            // Below the launcher's range: never its origin, so not kept.
            serde_json::json!(8080),
        ]);
        std::fs::write(
            &path,
            serde_json::json!({"embedded_retired_ports": [40000], "tunnel_ports": listed})
                .to_string(),
        )
        .unwrap();
        let mut store = ConfigStore::at_path(path);
        assert_eq!(
            store.get().unwrap().tunnel_ports,
            seeded,
            "bad entries are dropped"
        );
        store.record_tunnel_port(60000).unwrap();
        // A port already held takes no new place and keeps its own.
        store.record_tunnel_port(50000).unwrap();
        // A port the launcher never draws is not kept, and takes no place.
        store.record_tunnel_port(8081).unwrap();
        let err = store.record_tunnel_port(60001).unwrap_err();
        assert!(err.to_string().contains("ask for a port below"), "{err}");
        assert!(
            err.to_string().contains(&MAX_TUNNEL_PORTS.to_string()),
            "{err}"
        );
        let cfg = store.get().unwrap();
        seeded.push(60000);
        assert_eq!(cfg.tunnel_ports, seeded, "no port is ever dropped");
        let excluded = cfg.launcher_excluded_ports();
        assert!(
            excluded.contains(&40000) && excluded.contains(&50000) && excluded.contains(&60000)
        );
    }

    #[test]
    fn retired_embedded_ports_are_bounded_and_ignore_corrupt_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"embedded_port":41000,"embedded_retired_ports":[40000,"bad",65536,-1,null,0,40001]}"#).unwrap();
        let mut store = ConfigStore::at_path(path);
        let cfg = store.get().unwrap();
        assert_eq!(cfg.embedded_retired_ports, vec![40000, 40001]);
        for port in 41000..41020 {
            store.retire_embedded_port(port).unwrap();
        }
        let cfg = store.get().unwrap();
        assert_eq!(cfg.embedded_port, None);
        assert_eq!(cfg.embedded_retired_ports.len(), MAX_RETIRED_EMBEDDED_PORTS);
        assert_eq!(
            cfg.embedded_retired_ports,
            (41004..41020).collect::<Vec<_>>()
        );
    }

    /// `Config` does not deny unknown fields, so a file holding a key it lacks,
    /// such as the `collapsed_machines` list configs on disk may still carry,
    /// loads, and the next save writes only the fields `Config` has.
    #[test]
    fn a_config_holding_collapsed_machines_loads_and_saves_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"launcher_theme":"light","collapsed_machines":["local"]}"#,
        )
        .unwrap();
        let mut store = ConfigStore::at_path(path.clone());
        let cfg = store.get().expect("a config with collapsed_machines loads");
        assert_eq!(cfg.launcher_theme.as_deref(), Some("light"));
        store.save(&cfg).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["launcher_theme"], "light");
        assert!(saved.get("collapsed_machines").is_none(), "{saved}");
    }

    #[test]
    fn devserver_optional_fields_default() {
        // Only the connection essentials are required; script/label/
        // added_at/gateway selection default so a hand-written (or
        // pre-picker) config stays loadable.
        let raw = r#"{
            "id": "ds-1",
            "url": "http://127.0.0.1:8787"
        }"#;
        let ds: Devserver = serde_json::from_str(raw).expect("minimal load");
        assert_eq!(ds.id, "ds-1");
        assert_eq!(ds.url, "http://127.0.0.1:8787");
        assert_eq!(ds.script, "");
        assert_eq!(ds.label, "");
        assert_eq!(ds.token, "");
        assert!(!ds.token_stored);
        assert_eq!(ds.added_at, 0);
        assert_eq!(ds.gateway_owner, None);
        assert_eq!(ds.gateway_devserver_id, None);
    }

    /// The config carries devserver bearer tokens and token-bearing URLs, so a
    /// save has to leave it owner-only, including over a file an older build
    /// created at the process umask.
    #[cfg(unix)]
    #[test]
    fn config_save_is_owner_only_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;

        fn mode_of(path: &std::path::Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop").join("config.json");
        let mut store = ConfigStore::at_path(path.clone());
        let cfg = Config {
            launcher_theme: Some("dark".to_string()),
            ..Default::default()
        };

        store.save(&cfg).unwrap();

        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(store.get().unwrap().launcher_theme.as_deref(), Some("dark"));

        // atomic_write carries an existing file's mode across the rename, so a
        // config left world-readable by an older build is only narrowed if the
        // save chmods every time rather than on create.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        store.save(&cfg).unwrap();
        assert_eq!(mode_of(&path), 0o600);

        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "config.json")
            .collect();
        assert!(
            leftovers.is_empty(),
            "stray files beside the config: {leftovers:?}"
        );
    }

    /// The registry projects a stored `Devserver` to a wire `DevserverEntry`
    /// with the token elided and `has_token` reporting its presence; it never
    /// echoes the token value.
    #[test]
    fn registry_list_elides_token_reports_has_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(DevserverInput {
                url: None,
                host: "box.example.com".into(),
                port: 8787,
                label: Some("lab".into()),
                script: Some("ssh -L ...".into()),
                token: Some("tok_secret".into()),
                clear_token: false,
                auto_hide_control: false,
            })
            .expect("add");
        assert!(added.has_token);
        assert_eq!(added.host, "box.example.com");
        assert_eq!(added.port, 8787);
        assert_eq!(added.library_id, None);
        let listed = reg.list();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].has_token);
        // The token value never appears on the wire entry (no field for it);
        // the platform store holds it for the connect path, and the config
        // only flags it.
        let cfg = store.lock().unwrap().get().unwrap();
        assert!(cfg.devservers[0].token_stored);
        assert_eq!(cfg.devservers[0].token, "");
        assert_eq!(
            crate::auth::load_direct_token(&added.id)
                .unwrap()
                .as_deref(),
            Some("tok_secret")
        );
    }

    /// A devserver URL that carries a `?t=` bearer is shown without it: the
    /// wire url never echoes the token, whatever the row was stored with.
    #[test]
    fn registry_entry_url_never_carries_the_bearer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(DevserverInput {
                url: Some("http://box.example.com:8787/?t=tok_in_url".into()),
                host: String::new(),
                port: 0,
                label: None,
                script: None,
                token: None,
                clear_token: false,
                auto_hide_control: false,
            })
            .expect("add");
        assert!(!added.url.contains("tok_in_url"), "{}", added.url);
        let listed = reg.list();
        assert!(!listed[0].url.contains("tok_in_url"), "{}", listed[0].url);
    }

    /// The wire `connected` flag the launcher reads
    /// (`GET /api/library/devservers` -> `list` -> `entry_from_devserver`)
    /// derives from the shared `DevserverConns` membership, so dropping the conn
    /// flips it false while the config row stays. This is the mechanism that
    /// guarantees the launcher never shows a dead devserver as connected.
    #[test]
    fn registry_list_connected_tracks_conns_membership() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let conns = Arc::new(crate::devserver::DevserverConns::default());
        let connecting = empty_connecting();
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::clone(&conns),
            Arc::clone(&connecting),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "127.0.0.1".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        // No live conn yet: disconnected.
        assert_eq!(reg.list()[0].status, DevserverStatus::Disconnected);
        connecting.lock().unwrap().insert(id.clone());
        assert_eq!(reg.list()[0].status, DevserverStatus::Connecting);
        // A live conn (what connect_devserver_impl sets on a successful dial).
        conns.set(
            id.clone(),
            crate::devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: 8787,
                token: "tok".into(),
                name: "box".into(),
                gateway: None,
            },
        );
        assert_eq!(reg.list()[0].status, DevserverStatus::Connected);
        connecting.lock().unwrap().remove(&id);
        // The control terminal dies -> the flip drops the conn -> the wire entry
        // flips to status:disconnected, but the persisted config row is untouched
        // (so a re-run/edit can reconnect it).
        conns.remove(&id);
        assert_eq!(reg.list()[0].status, DevserverStatus::Disconnected);
        assert_eq!(store.lock().unwrap().get().unwrap().devservers.len(), 1);
        // Sign-in waits are gateway-level: a persisted row never reports
        // pending_signin (the wire key stays, pinned false).
        assert!(!reg.list()[0].pending_signin);
    }

    /// A live connection whose window/color feed sockets have gone down (the
    /// post-sleep half-open zombie) reports Unreachable, not a green Connected
    /// the fresh-TCP poll would otherwise keep lit. Gated on a live conn: with no
    /// conn, a lingering flag still reads Disconnected.
    #[test]
    fn registry_status_unreachable_when_feed_down_but_conn_lives() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let conns = Arc::new(crate::devserver::DevserverConns::default());
        let feed = Arc::new(crate::DevserverFeed::default());
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::clone(&conns),
            empty_connecting(),
            Arc::clone(&feed),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "127.0.0.1".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        conns.set(
            id.clone(),
            crate::devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: 8787,
                token: "tok".into(),
                name: "box".into(),
                gateway: None,
            },
        );
        // A live conn with a healthy feed reads Connected.
        assert_eq!(reg.list()[0].status, DevserverStatus::Connected);
        // The feed watchdog marks the sockets unreachable while the conn record
        // survives -> Unreachable.
        assert!(feed.set_unreachable(&id, true));
        assert_eq!(reg.list()[0].status, DevserverStatus::Unreachable);
        // Recovery clears it -> back to Connected.
        assert!(feed.set_unreachable(&id, false));
        assert_eq!(reg.list()[0].status, DevserverStatus::Connected);
        // Unreachable is a sub-state of a live conn: drop the conn and even a
        // lingering flag reads Disconnected, not Unreachable.
        feed.set_unreachable(&id, true);
        conns.remove(&id);
        assert_eq!(reg.list()[0].status, DevserverStatus::Disconnected);
    }

    /// `update` with a blank/absent token keeps the stored one; a non-blank
    /// token replaces it; `clear_token` removes it. URL/label/script are
    /// full-replace.
    #[test]
    fn registry_update_keeps_replaces_and_clears_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "127.0.0.1".into(),
                port: 8787,
                token: Some("tok_one".into()),
                ..Default::default()
            })
            .expect("add")
            .id;
        // The row's flag and the platform store's token, read back; the
        // config file itself never holds the token.
        let token_at = || {
            let row = store.lock().unwrap().get().unwrap().devservers[0].clone();
            assert_eq!(row.token, "", "the config holds no token");
            (
                row.token_stored,
                crate::auth::load_direct_token(&id).unwrap(),
            )
        };
        // Blank token + new label at the same address: the token survives,
        // the rest replace.
        let updated = reg
            .update(
                &id,
                DevserverInput {
                    host: "127.0.0.1".into(),
                    port: 8787,
                    label: Some("renamed".into()),
                    token: None,
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert_eq!(updated.label, "renamed");
        assert!(updated.has_token);
        assert_eq!(token_at(), (true, Some("tok_one".to_string())));
        // Blank token + an address that moves its origin: the token is the
        // old devserver's, so it is cleared.
        let moved = reg
            .update(
                &id,
                DevserverInput {
                    host: "127.0.0.1".into(),
                    port: 9000,
                    label: Some("renamed".into()),
                    token: None,
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert_eq!(moved.port, 9000);
        assert!(!moved.has_token);
        assert_eq!(token_at(), (false, None));
        // A token pasted with the moved address is kept.
        reg.update(
            &id,
            DevserverInput {
                host: "127.0.0.1".into(),
                port: 9001,
                token: Some("tok_moved".into()),
                ..Default::default()
            },
        )
        .expect("update")
        .expect("found");
        assert_eq!(token_at(), (true, Some("tok_moved".to_string())));
        // A non-blank token replaces it.
        reg.update(
            &id,
            DevserverInput {
                host: "127.0.0.1".into(),
                port: 9001,
                token: Some("tok_two".into()),
                ..Default::default()
            },
        )
        .expect("update")
        .expect("found");
        assert_eq!(token_at(), (true, Some("tok_two".to_string())));
        // An explicit clear removes it.
        let cleared = reg
            .update(
                &id,
                DevserverInput {
                    host: "127.0.0.1".into(),
                    port: 9001,
                    clear_token: true,
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(!cleared.has_token);
        assert_eq!(token_at(), (false, None));
    }

    #[test]
    fn registry_update_and_remove_missing_id_signal_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let reg = DevserverConfigRegistry::new(
            store,
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let missing = reg
            .update(
                "nope",
                DevserverInput {
                    host: "127.0.0.1".into(),
                    port: 8787,
                    ..Default::default()
                },
            )
            .expect("update ok");
        assert!(missing.is_none());
        assert!(!reg.remove("nope").expect("remove ok"));
    }

    /// `remove` fires the teardown hook ONLY when a row was actually dropped,
    /// with that id -- so the HTTP DELETE reaps the live connection, and a
    /// missing-id remove (or a not-found) doesn't fire a spurious teardown.
    #[test]
    fn registry_remove_fires_hook_only_when_a_row_was_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let fired: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_cell: Arc<OnceLock<DevserverRemoveHook>> = Arc::new(OnceLock::new());
        let fired_for_hook = Arc::clone(&fired);
        hook_cell
            .set(Arc::new(move |id: &str| {
                fired_for_hook.lock().unwrap().push(id.to_string());
                tauri::async_runtime::spawn(async {})
            }))
            .ok();
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&hook_cell),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "127.0.0.1".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        // Missing id: nothing dropped -> hook must NOT fire.
        assert!(!reg.remove("nope").expect("remove ok"));
        assert!(fired.lock().unwrap().is_empty());
        // Real id: row dropped -> hook fires once with that id.
        assert!(reg.remove(&id).expect("remove ok"));
        assert_eq!(fired.lock().unwrap().as_slice(), &[id]);
    }

    /// `update` fires the teardown hook once, with the row id, when the edit
    /// moves the row's origin, and never for a same-origin edit.
    #[test]
    fn registry_update_fires_hook_only_when_the_origin_moves() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let fired: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_cell: Arc<OnceLock<DevserverRemoveHook>> = Arc::new(OnceLock::new());
        let fired_for_hook = Arc::clone(&fired);
        hook_cell
            .set(Arc::new(move |id: &str| {
                fired_for_hook.lock().unwrap().push(id.to_string());
                tauri::async_runtime::spawn(async {})
            }))
            .ok();
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&hook_cell),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let input = |port: u16, label: &str| DevserverInput {
            host: "127.0.0.1".into(),
            port,
            label: Some(label.into()),
            ..Default::default()
        };
        let id = reg.add(input(8787, "one")).expect("add").id;
        // Same origin, other label: the connection stays.
        assert!(reg
            .update(&id, input(8787, "two"))
            .expect("update")
            .is_some());
        assert!(fired.lock().unwrap().is_empty());
        // Another port is another origin: the old connection is retired once.
        assert!(reg
            .update(&id, input(8788, "two"))
            .expect("update")
            .is_some());
        assert_eq!(fired.lock().unwrap().as_slice(), &[id]);
    }

    #[test]
    fn registry_add_rejects_an_empty_host() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let reg = DevserverConfigRegistry::new(
            store,
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        assert!(reg
            .add(DevserverInput {
                host: "".into(),
                port: 8787,
                ..Default::default()
            })
            .is_err());
    }

    // --- direct devserver tokens in the platform store ---
    //
    // The host tests' platform store is the process-wide credential map in
    // auth.rs, and its call log and failures are keyed by row id, so every
    // test below uses row ids no other test shares (minted UUIDs or names
    // unique to the test).

    /// A registry over a fresh config file, with that file's path.
    fn token_registry() -> (
        tempfile::TempDir,
        PathBuf,
        Arc<Mutex<ConfigStore>>,
        DevserverConfigRegistry,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = Arc::new(Mutex::new(ConfigStore::at_path(path.clone())));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        (dir, path, store, reg)
    }

    /// The config file at `path` holds no bearer: not `secret`, no legacy
    /// `token` field, and no `t` query parameter in any address.
    fn assert_no_token_at_rest(path: &Path, secret: &str) {
        let bytes = std::fs::read(path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        for needle in [secret, "\"token\"", "?t=", "&t="] {
            assert!(!text.contains(needle), "the config file holds {needle:?}");
        }
    }

    fn stored_row(store: &Mutex<ConfigStore>, id: &str) -> Devserver {
        store
            .lock()
            .unwrap()
            .get()
            .unwrap()
            .devservers
            .into_iter()
            .find(|d| d.id == id)
            .expect("the row is saved")
    }

    fn seed_rows(store: &Mutex<ConfigStore>, rows: Vec<Devserver>) {
        let mut store = store.lock().unwrap();
        let mut cfg = store.get().unwrap();
        cfg.devservers.extend(rows);
        store.save(&cfg).unwrap();
    }

    fn legacy_row(id: &str, url: &str, token: &str) -> Devserver {
        Devserver {
            token: token.to_string(),
            ..plain_row(id, url)
        }
    }

    fn stored_token(id: &str) -> Option<String> {
        crate::auth::load_direct_token(id).unwrap()
    }

    fn token_ops(id: &str) -> Vec<&'static str> {
        crate::auth::direct_token_ops_for_test(id)
    }

    /// Add a row at `host`:8787 whose token is in the platform store.
    fn add_with_token(reg: &DevserverConfigRegistry, host: &str, token: &str) -> String {
        reg.add(DevserverInput {
            host: host.into(),
            port: 8787,
            token: Some(token.into()),
            ..Default::default()
        })
        .expect("add")
        .id
    }

    #[test]
    fn registry_add_keeps_a_pasted_token_in_the_platform_store() {
        let (_dir, path, store, reg) = token_registry();
        let added = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                token: Some("  tok_add_pasted  ".into()),
                ..Default::default()
            })
            .expect("add");
        assert!(added.has_token);
        assert_eq!(token_ops(&added.id), ["store"]);
        assert_eq!(stored_token(&added.id).as_deref(), Some("tok_add_pasted"));
        let row = stored_row(&store, &added.id);
        assert!(row.token_stored);
        assert_eq!(row.token, "");
        assert_no_token_at_rest(&path, "tok_add_pasted");
    }

    #[test]
    fn registry_add_adopts_and_strips_a_token_in_the_address() {
        let (_dir, path, store, reg) = token_registry();
        let added = reg
            .add(DevserverInput {
                url: Some("https://box.example.com:8787/?t=tok_add_url&x=1".into()),
                ..Default::default()
            })
            .expect("add");
        assert!(added.has_token);
        assert_eq!(stored_token(&added.id).as_deref(), Some("tok_add_url"));
        let row = stored_row(&store, &added.id);
        assert_eq!(row.url, "https://box.example.com:8787/?x=1");
        assert!(row.token_stored);
        assert_no_token_at_rest(&path, "tok_add_url");
    }

    #[test]
    fn registry_add_with_a_failing_store_saves_no_row() {
        let (_dir, path, store, reg) = token_registry();
        reg.add(DevserverInput {
            host: "other.example.com".into(),
            port: 8787,
            ..Default::default()
        })
        .expect("add");
        let before = std::fs::read(&path).unwrap();
        let id = "ds-add-store-fails";
        let _failure = crate::auth::fail_direct_token_for_test(id, "store");
        name_next_devserver_id_for_test(id);
        let err = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                token: Some("tok_add_store_fails".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err, "injected direct token store failure");
        assert_eq!(token_ops(id), ["store"]);
        assert_eq!(std::fs::read(&path).unwrap(), before, "the config changed");
        assert_eq!(store.lock().unwrap().get().unwrap().devservers.len(), 1);
    }

    /// The save is failed by the store's own injected save failure, before
    /// the file is replaced.
    #[test]
    fn registry_add_whose_save_fails_clears_the_stored_token() {
        let (_dir, path, store, reg) = token_registry();
        let id = "ds-add-save-fails";
        name_next_devserver_id_for_test(id);
        store.lock().unwrap().fail_save_for_test(false, 0);
        let err = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                token: Some("tok_add_save_fails".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert_eq!(token_ops(id), ["store", "clear"]);
        assert_eq!(stored_token(id), None);
        assert!(!path.exists(), "no config was written");
    }

    #[test]
    fn registry_add_same_endpoint_with_a_token_overwrites_the_store() {
        let (_dir, path, store, reg) = token_registry();
        let id = "ds-merge-with-token";
        seed_rows(
            &store,
            vec![legacy_row(
                id,
                "https://box.example.com:8787/",
                "tok_merge_legacy",
            )],
        );
        let merged = reg
            .add(DevserverInput {
                url: Some("https://box.example.com:8787".into()),
                label: Some("lab".into()),
                token: Some("tok_merge_new".into()),
                ..Default::default()
            })
            .expect("add");
        assert_eq!(merged.id, id, "the endpoint keeps its row");
        assert!(merged.has_token);
        assert_eq!(token_ops(id), ["store"]);
        assert_eq!(stored_token(id).as_deref(), Some("tok_merge_new"));
        let row = stored_row(&store, id);
        assert!(row.token_stored);
        assert_eq!(row.token, "");
        assert_eq!(row.label, "lab");
        assert_no_token_at_rest(&path, "tok_merge_new");
        assert_no_token_at_rest(&path, "tok_merge_legacy");
    }

    #[test]
    fn registry_add_same_endpoint_without_a_token_keeps_the_store() {
        let (_dir, _path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_merge_keep");
        let ops = token_ops(&id);
        let merged = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                label: Some("renamed".into()),
                ..Default::default()
            })
            .expect("add");
        assert_eq!(merged.id, id);
        assert!(merged.has_token);
        assert_eq!(
            token_ops(&id),
            ops,
            "a merge without a token calls no store"
        );
        let row = stored_row(&store, &id);
        assert!(row.token_stored);
        assert_eq!(row.label, "renamed");
        assert_eq!(stored_token(&id).as_deref(), Some("tok_merge_keep"));
    }

    #[test]
    fn registry_update_same_origin_blank_token_keeps_the_store_without_store_calls() {
        let (_dir, _path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_update_keep");
        let ops = token_ops(&id);
        let updated = reg
            .update(
                &id,
                DevserverInput {
                    host: "box.example.com".into(),
                    port: 8787,
                    label: Some("renamed".into()),
                    token: Some("   ".into()),
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(updated.has_token);
        assert_eq!(token_ops(&id), ops, "a blank token calls no store");
        assert!(stored_row(&store, &id).token_stored);
        assert_eq!(stored_token(&id).as_deref(), Some("tok_update_keep"));
    }

    #[test]
    fn registry_update_replacement_token_overwrites_the_store() {
        let (_dir, path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_update_old");
        let updated = reg
            .update(
                &id,
                DevserverInput {
                    host: "box.example.com".into(),
                    port: 8787,
                    token: Some("tok_update_new".into()),
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(updated.has_token);
        assert_eq!(token_ops(&id), ["store", "store"]);
        assert_eq!(stored_token(&id).as_deref(), Some("tok_update_new"));
        assert!(stored_row(&store, &id).token_stored);
        assert_no_token_at_rest(&path, "tok_update_new");
    }

    #[test]
    fn registry_update_adopts_and_strips_a_token_in_the_address() {
        let (_dir, path, store, reg) = token_registry();
        let id = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        let updated = reg
            .update(
                &id,
                DevserverInput {
                    url: Some("http://box.example.com:8787/?t=tok_update_url".into()),
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(updated.has_token);
        assert_eq!(stored_token(&id).as_deref(), Some("tok_update_url"));
        let row = stored_row(&store, &id);
        assert_eq!(row.url, "http://box.example.com:8787/");
        assert!(row.token_stored);
        assert_no_token_at_rest(&path, "tok_update_url");
    }

    #[test]
    fn registry_update_clear_token_clears_the_store_and_the_flag() {
        let (_dir, path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_update_clear");
        let updated = reg
            .update(
                &id,
                DevserverInput {
                    url: Some("http://box.example.com:8787/?t=tok_update_ignored".into()),
                    clear_token: true,
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(!updated.has_token);
        assert_eq!(token_ops(&id), ["store", "clear"]);
        assert_eq!(stored_token(&id), None);
        let row = stored_row(&store, &id);
        assert!(!row.token_stored);
        assert_eq!(row.url, "http://box.example.com:8787/");
        assert_no_token_at_rest(&path, "tok_update_ignored");
    }

    #[test]
    fn registry_update_origin_move_clears_the_store() {
        let (_dir, _path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_update_moved");
        let moved = reg
            .update(
                &id,
                DevserverInput {
                    host: "other.example.com".into(),
                    port: 8787,
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(!moved.has_token);
        assert_eq!(token_ops(&id), ["store", "clear"]);
        assert_eq!(stored_token(&id), None);
        assert!(!stored_row(&store, &id).token_stored);
    }

    #[test]
    fn registry_update_origin_move_with_a_pasted_token_overwrites_the_store() {
        let (_dir, path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_update_old_origin");
        let moved = reg
            .update(
                &id,
                DevserverInput {
                    host: "other.example.com".into(),
                    port: 8787,
                    token: Some("tok_update_new_origin".into()),
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(moved.has_token);
        assert_eq!(token_ops(&id), ["store", "store"]);
        assert_eq!(stored_token(&id).as_deref(), Some("tok_update_new_origin"));
        assert!(stored_row(&store, &id).token_stored);
        assert_no_token_at_rest(&path, "tok_update_new_origin");
    }

    /// An edit moving a row to another origin with a new token, whose save
    /// fails before it replaces the file, takes that token out of the
    /// platform store: the row is still at its old address, where a connect
    /// would send it.
    #[test]
    fn an_origin_moving_edit_whose_save_fails_unpublished_clears_the_new_token() {
        let (_dir, _path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_move_unsaved_old");
        store.lock().unwrap().fail_save_for_test(false, 0);
        let err = reg
            .update(
                &id,
                DevserverInput {
                    host: "other.example.com".into(),
                    port: 8787,
                    token: Some("tok_move_unsaved_new".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert_eq!(token_ops(&id), ["store", "store", "clear"]);
        assert_eq!(stored_token(&id), None);
        let row = stored_row(&store, &id);
        assert_eq!(row.url, "http://box.example.com:8787/");
        assert!(row.token_stored);
    }

    /// An edit moving a row to another origin with a new token, whose save
    /// fails after its rename published the row at the new origin, keeps
    /// that token: the file names the address it belongs to.
    #[test]
    fn an_origin_moving_edit_whose_save_fails_after_publication_keeps_the_new_token() {
        let (_dir, _path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_move_published_old");
        store.lock().unwrap().fail_save_for_test(true, 0);
        let err = reg
            .update(
                &id,
                DevserverInput {
                    host: "other.example.com".into(),
                    port: 8787,
                    token: Some("tok_move_published_new".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert_eq!(token_ops(&id), ["store", "store"]);
        assert_eq!(stored_token(&id).as_deref(), Some("tok_move_published_new"));
        let row = stored_row(&store, &id);
        assert_eq!(row.url, "http://other.example.com:8787/");
        assert!(row.token_stored);
    }

    /// An edit moving a row to another origin with a new token, whose save
    /// fails with a file that then cannot be read, takes that token out of
    /// the platform store: nothing shows the row left its old address. The
    /// row that did reach the file is then flagged without a token, which a
    /// connect refuses and drops the flag of.
    #[test]
    fn an_origin_moving_edit_whose_save_and_readback_fail_clears_the_new_token() {
        let (_dir, path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_move_unreadable_old");
        store.lock().unwrap().fail_save_and_readback_for_test();
        let err = reg
            .update(
                &id,
                DevserverInput {
                    host: "other.example.com".into(),
                    port: 8787,
                    token: Some("tok_move_unreadable_new".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert_eq!(token_ops(&id), ["store", "store", "clear"]);
        assert_eq!(stored_token(&id), None);
        let saved: Config = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved
            .devservers
            .iter()
            .any(|d| d.id == id && d.url == "http://other.example.com:8787/"));
    }

    /// An edit moving a row to another origin with a new token, whose read
    /// of the config after the platform store write fails, saved nothing, so
    /// it takes that token out of the platform store again.
    #[test]
    fn an_origin_moving_edit_whose_config_read_fails_after_the_store_write_clears_the_new_token() {
        /// A platform store that fails the config's reads from its first
        /// store write on, and logs its calls.
        struct FailReadsOnStore {
            store: Arc<Mutex<ConfigStore>>,
            calls: Mutex<Vec<String>>,
        }
        impl crate::platform::MobilePlatform for FailReadsOnStore {
            fn client_label_prefix(&self) -> &'static str {
                "fail-reads"
            }
            fn build_id(&self) -> &'static str {
                "fail-reads"
            }
            fn install_webview_proxy(&self, _: std::net::SocketAddr) -> Result<(), String> {
                unreachable!("the edit only changes a token")
            }
            fn install_cookies(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<crate::wireguard::AccessGuard>,
            ) -> Result<(), String> {
                unreachable!("the edit only changes a token")
            }
            fn stop_webview_loading(&self, _: &str) -> Result<(), String> {
                unreachable!("the edit only changes a token")
            }
            fn start_signin(
                &self,
                _: &str,
                _: &str,
                _: Arc<crate::gateway::GatewayAttempt>,
                _: tokio::sync::watch::Receiver<bool>,
            ) -> Result<(), String> {
                unreachable!("the edit only changes a token")
            }
            fn load_pat(&self, _: &str) -> Result<Option<crate::auth::StoredPat>, String> {
                unreachable!("the edit only changes a token")
            }
            fn store_pat(&self, account: &str, _: &crate::auth::StoredPat) -> Result<(), String> {
                self.calls.lock().unwrap().push(format!("store:{account}"));
                self.store.lock().unwrap().fail_reads_for_test();
                Ok(())
            }
            fn clear_pat(&self, account: &str) -> Result<(), String> {
                self.calls.lock().unwrap().push(format!("clear:{account}"));
                Ok(())
            }
        }

        let (_dir, path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_move_unread_old");
        let before = std::fs::read(&path).unwrap();
        let platform = Arc::new(FailReadsOnStore {
            store: Arc::clone(&store),
            calls: Mutex::default(),
        });
        let err = crate::platform::with_test_platform(platform.clone(), || {
            reg.update(
                &id,
                DevserverInput {
                    host: "other.example.com".into(),
                    port: 8787,
                    token: Some("tok_move_unread_new".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap_err();
        assert!(err.contains("injected config read failure"), "{err}");
        let account = crate::auth::direct_account(&id);
        assert_eq!(
            *platform.calls.lock().unwrap(),
            [format!("store:{account}"), format!("clear:{account}")]
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "the config changed");
    }

    #[test]
    fn registry_update_clear_failure_leaves_the_config_unchanged() {
        let (_dir, path, _store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_update_clear_fails");
        let before = std::fs::read(&path).unwrap();
        let failure = crate::auth::fail_direct_token_for_test(&id, "clear");
        let err = reg
            .update(
                &id,
                DevserverInput {
                    host: "box.example.com".into(),
                    port: 8787,
                    label: Some("renamed".into()),
                    clear_token: true,
                    ..Default::default()
                },
            )
            .unwrap_err();
        drop(failure);
        assert_eq!(err, "injected direct token clear failure");
        assert_eq!(std::fs::read(&path).unwrap(), before, "the config changed");
        assert_eq!(stored_token(&id).as_deref(), Some("tok_update_clear_fails"));
    }

    #[test]
    fn registry_remove_clears_the_stored_token() {
        let (_dir, _path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_remove");
        assert!(reg.remove(&id).expect("remove"));
        assert_eq!(token_ops(&id), ["store", "clear"]);
        assert_eq!(stored_token(&id), None);
        assert!(store.lock().unwrap().get().unwrap().devservers.is_empty());
    }

    #[test]
    fn registry_remove_refuses_when_the_token_clear_fails() {
        let (_dir, path, store, reg) = token_registry();
        let id = add_with_token(&reg, "box.example.com", "tok_remove_fails");
        let before = std::fs::read(&path).unwrap();
        let failure = crate::auth::fail_direct_token_for_test(&id, "clear");
        let err = reg.remove(&id).unwrap_err();
        drop(failure);
        assert_eq!(err, "injected direct token clear failure");
        assert_eq!(std::fs::read(&path).unwrap(), before, "the config changed");
        assert!(stored_row(&store, &id).token_stored, "the row is kept");
        assert_eq!(stored_token(&id).as_deref(), Some("tok_remove_fails"));
    }

    #[test]
    fn registry_list_reports_has_token_from_the_flag_without_store_calls() {
        let (_dir, _path, store, reg) = token_registry();
        let flagged = "ds-list-flagged";
        let legacy = "ds-list-legacy";
        let bare = "ds-list-bare";
        seed_rows(
            &store,
            vec![
                Devserver {
                    token_stored: true,
                    ..plain_row(flagged, "https://a.example.com:8787/")
                },
                legacy_row(legacy, "https://b.example.com:8787/", "tok_list_legacy"),
                plain_row(bare, "https://c.example.com:8787/"),
            ],
        );
        let listed: Vec<(String, bool)> = reg
            .list()
            .into_iter()
            .map(|entry| (entry.id, entry.has_token))
            .collect();
        assert_eq!(
            listed,
            [
                (flagged.to_string(), true),
                (legacy.to_string(), true),
                (bare.to_string(), false)
            ]
        );
        for id in [flagged, legacy, bare] {
            assert!(token_ops(id).is_empty(), "list called the store for {id}");
        }
    }

    #[test]
    fn devserver_debug_redacts_the_legacy_token() {
        let row = legacy_row("ds-debug", "https://box.example.com:8787/", "tok_debug");
        let shown = format!("{row:?}");
        assert!(!shown.contains("tok_debug"), "{shown}");
        assert!(shown.contains("token: \"<redacted>\""), "{shown}");
        assert!(shown.contains("id: \"ds-debug\""), "{shown}");
        let bare = format!("{:?}", plain_row("ds-debug", "https://box.example.com/"));
        assert!(bare.contains("token: \"\""), "{bare}");
    }

    #[test]
    fn migration_moves_a_legacy_token_once() {
        let (_dir, path, store, _reg) = token_registry();
        let id = "ds-migrate-once";
        seed_rows(
            &store,
            vec![legacy_row(
                id,
                "https://box.example.com:8787/",
                "tok_migrate_once",
            )],
        );
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 1);
        assert_eq!(token_ops(id), ["store"]);
        assert_eq!(stored_token(id).as_deref(), Some("tok_migrate_once"));
        let row = stored_row(&store, id);
        assert!(row.token_stored);
        assert_eq!(row.token, "");
        assert_eq!(row.url, "https://box.example.com:8787/");
        assert_no_token_at_rest(&path, "tok_migrate_once");
    }

    #[test]
    fn migration_second_run_makes_no_store_calls_and_leaves_the_file_alone() {
        let (_dir, path, store, _reg) = token_registry();
        let id = "ds-migrate-twice";
        seed_rows(
            &store,
            vec![legacy_row(
                id,
                "https://box.example.com:8787/?t=tok_migrate_twice",
                "tok_migrate_twice",
            )],
        );
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 1);
        let ops = token_ops(id);
        let bytes = std::fs::read(&path).unwrap();
        // A second save would fail here, so an Ok also says nothing was saved.
        store.lock().unwrap().fail_save_for_test(false, 0);
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 0);
        assert_eq!(token_ops(id), ops);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn migration_store_failure_leaves_that_row_in_clear_while_another_migrates() {
        let (_dir, path, store, _reg) = token_registry();
        let failing = legacy_row(
            "ds-migrate-fails",
            "https://a.example.com:8787/",
            "tok_migrate_fails",
        );
        let failing_url = plain_row(
            "ds-migrate-fails-url",
            "https://b.example.com:8787/?t=tok_migrate_fails_url",
        );
        let moving = legacy_row(
            "ds-migrate-moves",
            "https://c.example.com:8787/",
            "tok_migrate_moves",
        );
        seed_rows(
            &store,
            vec![failing.clone(), failing_url.clone(), moving.clone()],
        );
        let _failures = [
            crate::auth::fail_direct_token_for_test(&failing.id, "store"),
            crate::auth::fail_direct_token_for_test(&failing_url.id, "store"),
        ];
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 1);
        assert_eq!(stored_row(&store, &failing.id), failing);
        assert_eq!(
            stored_row(&store, &failing_url.id),
            failing_url,
            "the address keeps the only copy of its token"
        );
        assert!(stored_row(&store, &moving.id).token_stored);
        assert_eq!(
            stored_token(&moving.id).as_deref(),
            Some("tok_migrate_moves")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("tok_migrate_moves"));
    }

    #[test]
    fn migration_after_a_crash_stores_again_and_saves() {
        let (_dir, path, store, _reg) = token_registry();
        let id = "ds-migrate-crash";
        // The store write of an earlier start landed; its save did not.
        crate::auth::store_direct_token(id, "tok_migrate_crash").unwrap();
        seed_rows(
            &store,
            vec![legacy_row(
                id,
                "https://box.example.com:8787/",
                "tok_migrate_crash",
            )],
        );
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 1);
        assert_eq!(token_ops(id), ["store", "store"]);
        assert_eq!(stored_token(id).as_deref(), Some("tok_migrate_crash"));
        assert!(stored_row(&store, id).token_stored);
        assert_no_token_at_rest(&path, "tok_migrate_crash");
    }

    #[test]
    fn migration_adopts_and_strips_a_legacy_address_token() {
        let (_dir, path, store, _reg) = token_registry();
        let id = "ds-migrate-url";
        seed_rows(
            &store,
            vec![plain_row(
                id,
                "https://box.example.com:8787/?t=tok_migrate_url",
            )],
        );
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 1);
        assert_eq!(stored_token(id).as_deref(), Some("tok_migrate_url"));
        let row = stored_row(&store, id);
        assert!(row.token_stored);
        assert_eq!(row.url, "https://box.example.com:8787/");
        assert_no_token_at_rest(&path, "tok_migrate_url");
    }

    /// A blank `t` in a stored address carries no secret: the migration drops
    /// it from the address without a store call.
    #[test]
    fn migration_strips_a_blank_address_token_without_store_calls() {
        let (_dir, path, store, _reg) = token_registry();
        let id = "ds-migrate-blank-url";
        seed_rows(
            &store,
            vec![plain_row(id, "https://blank.example.com:8787/?t=")],
        );
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 0);
        assert!(token_ops(id).is_empty());
        let row = stored_row(&store, id);
        assert!(!row.token_stored);
        assert_eq!(row.url, "https://blank.example.com:8787/");
        let bytes = std::fs::read_to_string(&path).unwrap();
        assert!(!bytes.contains("?t="), "{bytes}");
    }

    /// A store call from a registry method hands the worker off only on a
    /// multi-thread runtime; `block_in_place` would panic on a current-thread
    /// one.
    #[test]
    fn registry_store_calls_run_on_either_runtime_flavor() {
        let (_dir, _path, _store, reg) = token_registry();
        let reg = Arc::new(reg);
        let current = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let id = current.block_on(async { add_with_token(&reg, "a.example.com", "tok_current") });
        assert_eq!(stored_token(&id).as_deref(), Some("tok_current"));
        let multi = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        let worker_reg = Arc::clone(&reg);
        let on_worker = multi.spawn(async move {
            let id = add_with_token(&worker_reg, "b.example.com", "tok_multi");
            assert!(worker_reg.remove(&id).expect("remove"));
            id
        });
        let id = multi.block_on(on_worker).unwrap();
        assert_eq!(token_ops(&id), ["store", "clear"]);
        assert_eq!(stored_token(&id), None);
    }

    // --- direct tokens at rest: base-compatible checks ---
    //
    // Only APIs the registry already had before the platform store held the
    // token, so this block also runs against that tree, where it fails.

    #[test]
    fn direct_token_at_rest_add_with_a_token_writes_no_token_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = Arc::new(Mutex::new(ConfigStore::at_path(path.clone())));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            Arc::new(Mutex::new(HashSet::new())),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                token: Some("tok_at_rest_add".into()),
                ..Default::default()
            })
            .expect("add");
        assert!(added.has_token);
        assert!(reg.list()[0].has_token);
        let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(
            !text.contains("tok_at_rest_add"),
            "the config file holds the token"
        );
        assert!(
            !text.contains("\"token\""),
            "the config file has a token field"
        );
    }

    #[test]
    fn direct_token_at_rest_add_with_an_address_token_stores_no_t() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = Arc::new(Mutex::new(ConfigStore::at_path(path.clone())));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            Arc::new(Mutex::new(HashSet::new())),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        reg.add(DevserverInput {
            url: Some("https://box.example.com:8787/?t=tok_at_rest_url".into()),
            ..Default::default()
        })
        .expect("add");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let url = saved["devservers"][0]["url"].as_str().unwrap();
        assert!(
            !url.contains("?t=") && !url.contains("&t="),
            "the stored address carries its token"
        );
        let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(
            !text.contains("tok_at_rest_url"),
            "the config file holds the token"
        );
    }

    #[test]
    fn direct_token_at_rest_update_with_a_replacement_writes_no_token_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = Arc::new(Mutex::new(ConfigStore::at_path(path.clone())));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            Arc::new(Mutex::new(HashSet::new())),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        let updated = reg
            .update(
                &id,
                DevserverInput {
                    host: "box.example.com".into(),
                    port: 8787,
                    token: Some("tok_at_rest_update".into()),
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(updated.has_token);
        let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(
            !text.contains("tok_at_rest_update"),
            "the config file holds the token"
        );
        assert!(
            !text.contains("\"token\""),
            "the config file has a token field"
        );
    }

    /// The registry's edits hold the store's direct token lock, the one a
    /// connect that finds a token missing reads again under.
    #[test]
    fn registry_edits_take_the_stores_direct_token_lock() {
        let (_dir, _path, store, reg) = token_registry();
        let shared = store.lock().unwrap().direct_token_writes();
        assert!(Arc::ptr_eq(&reg.writes, &shared));
    }

    // --- direct tokens: address parsing, merges, migration, failed saves ---

    /// The address helpers read `t` as `url::Url::query_pairs` does: a
    /// percent-encoded key is `t`, a blank `t` does not hide a later one, and
    /// a `?` inside the fragment starts no query.
    #[test]
    fn url_helpers_read_the_t_parameter_as_url_parsing_does() {
        let cases: [(&str, &str, Option<&str>); 5] = [
            (
                "https://p1.example.com:8787/?%74=tok_fr_pct_q",
                "https://p1.example.com:8787/",
                Some("tok_fr_pct_q"),
            ),
            (
                "https://p2.example.com:8787/?x=1&%74=tok_fr_pct_amp",
                "https://p2.example.com:8787/?x=1",
                Some("tok_fr_pct_amp"),
            ),
            (
                "https://e1.example.com:8787/?t=&t=tok_fr_second",
                "https://e1.example.com:8787/",
                Some("tok_fr_second"),
            ),
            (
                "https://e2.example.com:8787/?t=%20&t=tok_fr_second_blank",
                "https://e2.example.com:8787/",
                Some("tok_fr_second_blank"),
            ),
            (
                "https://f.example.com:8787/#frag?t=foo",
                "https://f.example.com:8787/#frag?t=foo",
                None,
            ),
        ];
        for (case, (url, shown, token)) in cases.into_iter().enumerate() {
            assert_eq!(display_devserver_url(url), shown, "case {case}");
            assert_eq!(url_carries_token(url), token.is_some(), "case {case}");
            assert_eq!(url_token(url).as_deref(), token, "case {case}");
            assert_eq!(
                split_url_token(url),
                (shown.to_string(), token.map(str::to_string)),
                "case {case}"
            );
        }
    }

    /// An address that does not parse is refused without its `t` bearer in
    /// the error, by an add, an edit, the connect's parse, and the
    /// normalizer.
    #[test]
    fn a_malformed_address_is_refused_without_its_bearer() {
        let (_dir, _path, _store, reg) = token_registry();
        let id = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        for (case, url) in [
            "https://bad host:8787/?t=tok_malformed_secret",
            "https://box.example.com:99999/?x=1&t=tok_malformed_secret",
        ]
        .into_iter()
        .enumerate()
        {
            let input = || DevserverInput {
                url: Some(url.into()),
                ..Default::default()
            };
            for (from, err) in [
                ("add", reg.add(input()).unwrap_err()),
                ("update", reg.update(&id, input()).unwrap_err()),
                (
                    "connect",
                    crate::devserver::direct_conn(url, "").unwrap_err(),
                ),
                (
                    "normalize",
                    crate::devserver::normalize_devserver_url(url).unwrap_err(),
                ),
            ] {
                assert!(
                    !err.contains("tok_malformed_secret"),
                    "case {case}: the {from} error names the bearer"
                );
                assert!(
                    err.starts_with("invalid devserver URL"),
                    "case {case}: {from}: {err}"
                );
            }
        }
    }

    /// A `t` whose key carries an ASCII tab or newline, which URL parsing
    /// drops, is the `t` parameter to every address helper too, so a start
    /// moves its token into the platform store and keeps none of it in the
    /// file, and a row's debug output never shows it.
    #[test]
    fn a_t_split_by_a_tab_or_newline_is_the_token_too() {
        let (_dir, path, store, _reg) = token_registry();
        let cases: [(&str, &str, &str, &str); 3] = [
            (
                "ds-ws-tab",
                "https://w1.example.com:8787/?\tt=tok_ws_tab",
                "https://w1.example.com:8787/",
                "tok_ws_tab",
            ),
            (
                "ds-ws-cr",
                "https://w2.example.com:8787/?x=1&t\r=tok_ws_cr#f",
                "https://w2.example.com:8787/?x=1#f",
                "tok_ws_cr",
            ),
            (
                "ds-ws-lf",
                "https://w3.example.com:8787/?%7\n4=tok_ws_lf",
                "https://w3.example.com:8787/",
                "tok_ws_lf",
            ),
        ];
        for (case, (id, url, shown, token)) in cases.iter().enumerate() {
            assert_eq!(display_devserver_url(url), *shown, "case {case}");
            assert!(url_carries_token(url), "case {case}");
            assert_eq!(url_token(url).as_deref(), Some(*token), "case {case}");
            let debug = format!("{:?}", plain_row(id, url));
            assert!(!debug.contains(token), "case {case}: the debug output");
        }
        seed_rows(
            &store,
            cases
                .iter()
                .map(|(id, url, _, _)| plain_row(id, url))
                .collect(),
        );
        assert_eq!(migrate_direct_tokens(&store).unwrap(), cases.len());
        for (case, (id, _, shown, token)) in cases.iter().enumerate() {
            assert_eq!(stored_token(id).as_deref(), Some(*token), "case {case}");
            let row = stored_row(&store, id);
            assert_eq!(row.url, *shown, "case {case}");
            assert!(row.token_stored, "case {case}");
            assert_no_token_at_rest(&path, token);
        }
    }

    /// An add or an edit takes the token of an address whose `t` is
    /// percent-encoded or follows a blank one and keeps none of it in the
    /// file; a `t` inside the fragment is no token and stays.
    #[test]
    fn add_and_update_take_the_t_parameter_as_url_parsing_does() {
        let cases: [(&str, &str, &str, Option<&str>); 5] = [
            ("p1", "/?%74=tok_fr_rw_pct_q", "/", Some("tok_fr_rw_pct_q")),
            (
                "p2",
                "/?x=1&%74=tok_fr_rw_pct_amp",
                "/?x=1",
                Some("tok_fr_rw_pct_amp"),
            ),
            (
                "e1",
                "/?t=&t=tok_fr_rw_second",
                "/",
                Some("tok_fr_rw_second"),
            ),
            (
                "e2",
                "/?t=%20&t=tok_fr_rw_second_blank",
                "/",
                Some("tok_fr_rw_second_blank"),
            ),
            ("f", "/#frag?t=foo", "/#frag?t=foo", None),
        ];
        for (case, (host, tail, kept, token)) in cases.into_iter().enumerate() {
            let origin = format!("https://{host}.example.com:8787");
            let (_dir, path, store, reg) = token_registry();
            let added = reg
                .add(DevserverInput {
                    url: Some(format!("{origin}{tail}")),
                    ..Default::default()
                })
                .expect("add");
            let edited = reg
                .add(DevserverInput {
                    url: Some(format!("https://edit-{host}.example.com:8787/")),
                    ..Default::default()
                })
                .expect("add")
                .id;
            let updated = reg
                .update(
                    &edited,
                    DevserverInput {
                        url: Some(format!("https://edit-{host}.example.com:8787{tail}")),
                        ..Default::default()
                    },
                )
                .expect("update")
                .expect("found");
            for (entry, origin) in [
                (added, origin),
                (updated, format!("https://edit-{host}.example.com:8787")),
            ] {
                assert_eq!(entry.has_token, token.is_some(), "case {case}");
                assert_eq!(stored_token(&entry.id).as_deref(), token, "case {case}");
                let row = stored_row(&store, &entry.id);
                assert_eq!(row.url, format!("{origin}{kept}"), "case {case}");
                assert_eq!(row.token_stored, token.is_some(), "case {case}");
            }
            if let Some(token) = token {
                assert_no_token_at_rest(&path, token);
            }
        }
    }

    /// A start moves a token whose `t` is percent-encoded or follows a blank
    /// one and keeps none of it in the file, so the next start finds nothing
    /// to move; a `t` inside the fragment is no token and stays.
    #[test]
    fn migration_takes_the_t_parameter_as_url_parsing_does() {
        let (_dir, path, store, _reg) = token_registry();
        let moved: [(&str, &str, &str, &str); 4] = [
            (
                "ds-fr-mig-pct-q",
                "https://p1.example.com:8787/?%74=tok_fr_mig_pct_q",
                "https://p1.example.com:8787/",
                "tok_fr_mig_pct_q",
            ),
            (
                "ds-fr-mig-pct-amp",
                "https://p2.example.com:8787/?x=1&%74=tok_fr_mig_pct_amp",
                "https://p2.example.com:8787/?x=1",
                "tok_fr_mig_pct_amp",
            ),
            (
                "ds-fr-mig-second",
                "https://e1.example.com:8787/?t=&t=tok_fr_mig_second",
                "https://e1.example.com:8787/",
                "tok_fr_mig_second",
            ),
            (
                "ds-fr-mig-second-blank",
                "https://e2.example.com:8787/?t=%20&t=tok_fr_mig_second_blank",
                "https://e2.example.com:8787/",
                "tok_fr_mig_second_blank",
            ),
        ];
        let fragment = plain_row(
            "ds-fr-mig-fragment",
            "https://f.example.com:8787/#frag?t=foo",
        );
        let mut rows: Vec<Devserver> = moved
            .iter()
            .map(|(id, url, _, _)| plain_row(id, url))
            .collect();
        rows.push(fragment.clone());
        seed_rows(&store, rows);
        assert_eq!(migrate_direct_tokens(&store).unwrap(), moved.len());
        assert!(token_ops(&fragment.id).is_empty());
        assert_eq!(stored_row(&store, &fragment.id), fragment);
        let text = std::fs::read_to_string(&path).unwrap();
        for (case, (id, _, url, token)) in moved.iter().enumerate() {
            assert_eq!(token_ops(id), ["store"], "case {case}");
            let row = stored_row(&store, id);
            assert_eq!(row.url, *url, "case {case}");
            assert!(row.token_stored, "case {case}");
            assert!(
                !text.contains(token),
                "case {case}: the file holds the token"
            );
        }
        // A second start finds nothing left to move or save.
        store.lock().unwrap().fail_save_for_test(false, 0);
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 0);
        for (case, (id, _, _, token)) in moved.iter().enumerate() {
            assert_eq!(token_ops(id), ["store"], "case {case}");
            assert_eq!(stored_token(id).as_deref(), Some(*token), "case {case}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    /// A same-endpoint add with a token onto a row whose address still holds
    /// an older `t` drops that `t`, so a later start has nothing to move over
    /// the new token.
    #[test]
    fn merge_with_a_token_onto_an_address_token_row_survives_migration() {
        let (_dir, path, store, reg) = token_registry();
        let id = "ds-fr-merge-url";
        seed_rows(
            &store,
            vec![plain_row(
                id,
                "https://box.example.com:8787/?t=tok_fr_merge_old",
            )],
        );
        let merged = reg
            .add(DevserverInput {
                url: Some("https://box.example.com:8787".into()),
                token: Some("tok_fr_merge_new".into()),
                ..Default::default()
            })
            .expect("add");
        assert_eq!(merged.id, id, "the endpoint keeps its row");
        assert_no_token_at_rest(&path, "tok_fr_merge_old");
        migrate_direct_tokens(&store).unwrap();
        assert_eq!(token_ops(id), ["store"]);
        assert_eq!(stored_token(id).as_deref(), Some("tok_fr_merge_new"));
        let row = stored_row(&store, id);
        assert!(row.token_stored);
        assert_eq!(row.url, "https://box.example.com:8787/");
        assert_no_token_at_rest(&path, "tok_fr_merge_new");
    }

    /// A same-endpoint add without a token keeps an address's `t` only while
    /// it is the row's only copy of its token, and drops it beside a stored
    /// token, beside a legacy token field, and when it is blank.
    #[test]
    fn merge_without_a_token_keeps_an_address_t_only_as_the_only_copy() {
        let (_dir, _path, store, reg) = token_registry();
        let only_copy = plain_row(
            "ds-fr-only-copy",
            "https://a.example.com:8787/?t=tok_fr_only_copy",
        );
        let flagged = Devserver {
            token_stored: true,
            ..plain_row(
                "ds-fr-flagged",
                "https://b.example.com:8787/?t=tok_fr_flagged_stale",
            )
        };
        let in_field = legacy_row(
            "ds-fr-in-field",
            "https://c.example.com:8787/?t=tok_fr_field_url",
            "tok_fr_field",
        );
        let blank = plain_row("ds-fr-blank-t", "https://d.example.com:8787/?t=");
        seed_rows(
            &store,
            vec![
                only_copy.clone(),
                flagged.clone(),
                in_field.clone(),
                blank.clone(),
            ],
        );
        for host in ["a", "b", "c", "d"] {
            reg.add(DevserverInput {
                url: Some(format!("https://{host}.example.com:8787")),
                label: Some("renamed".into()),
                ..Default::default()
            })
            .expect("add");
        }
        let kept = stored_row(&store, &only_copy.id);
        assert_eq!(kept.url, only_copy.url, "the only copy of a token stays");
        assert_eq!(kept.label, "renamed");
        for (row, url) in [
            (&flagged, "https://b.example.com:8787/"),
            (&in_field, "https://c.example.com:8787/"),
            (&blank, "https://d.example.com:8787/"),
        ] {
            let merged = stored_row(&store, &row.id);
            assert_eq!(merged.url, url, "{}", row.id);
            assert_eq!(merged.token, row.token, "{}", row.id);
            assert_eq!(merged.token_stored, row.token_stored, "{}", row.id);
        }
        for row in [&only_copy, &flagged, &in_field, &blank] {
            assert!(token_ops(&row.id).is_empty(), "{}", row.id);
        }
    }

    /// A start never moves what the file still holds over a flagged row's
    /// stored token: the platform store's copy is the newer one. The
    /// leftovers go from the file without a store call.
    #[test]
    fn migration_never_overwrites_a_flagged_rows_stored_token() {
        let (_dir, path, store, _reg) = token_registry();
        let in_field = "ds-fr-flagged-field";
        let in_url = "ds-fr-flagged-url";
        crate::auth::store_direct_token(in_field, "tok_fr_current_field").unwrap();
        crate::auth::store_direct_token(in_url, "tok_fr_current_url").unwrap();
        seed_rows(
            &store,
            vec![
                Devserver {
                    token: "tok_fr_stale_field".into(),
                    token_stored: true,
                    ..plain_row(in_field, "https://a.example.com:8787/")
                },
                Devserver {
                    token_stored: true,
                    ..plain_row(in_url, "https://b.example.com:8787/?t=tok_fr_stale_url")
                },
            ],
        );
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 0);
        assert_eq!(token_ops(in_field), ["store"]);
        assert_eq!(token_ops(in_url), ["store"]);
        assert_eq!(
            stored_token(in_field).as_deref(),
            Some("tok_fr_current_field")
        );
        assert_eq!(stored_token(in_url).as_deref(), Some("tok_fr_current_url"));
        for (id, url) in [
            (in_field, "https://a.example.com:8787/"),
            (in_url, "https://b.example.com:8787/"),
        ] {
            let row = stored_row(&store, id);
            assert!(row.token_stored, "{id}");
            assert_eq!(row.token, "", "{id}");
            assert_eq!(row.url, url, "{id}");
        }
        assert_no_token_at_rest(&path, "tok_fr_stale_field");
        assert_no_token_at_rest(&path, "tok_fr_stale_url");
    }

    /// A row's debug output names its address without the `t` bearer, and a
    /// blank legacy field reads as no token.
    #[test]
    fn devserver_debug_redacts_an_address_token() {
        let row = Devserver {
            token: "   ".into(),
            ..plain_row(
                "ds-fr-debug",
                "https://box.example.com:8787/?t=tok_fr_debug_url&x=1",
            )
        };
        let shown = format!("{row:?}");
        assert!(
            !shown.contains("tok_fr_debug_url"),
            "the debug output holds the address token"
        );
        assert!(
            shown.contains("url: \"https://box.example.com:8787/?x=1\""),
            "the debug output drops more than the token"
        );
        assert!(
            shown.contains("token: \"\""),
            "a blank field reads as a token"
        );
    }

    /// A whitespace-only legacy token is no token: the row reports none, and
    /// a start drops the field without a store call.
    #[test]
    fn a_blank_legacy_token_reports_none_and_migrates_without_store_calls() {
        let (_dir, path, store, reg) = token_registry();
        let id = "ds-fr-blank-field";
        seed_rows(
            &store,
            vec![legacy_row(id, "https://box.example.com:8787/", "   ")],
        );
        assert!(!reg.list()[0].has_token, "a blank legacy token is no token");
        assert_eq!(migrate_direct_tokens(&store).unwrap(), 0);
        assert!(token_ops(id).is_empty());
        let row = stored_row(&store, id);
        assert_eq!(row.token, "");
        assert!(!row.token_stored);
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("\"token\""));
        assert!(!reg.list()[0].has_token);
    }

    /// A stored address that does not parse is named without its `t` bearer
    /// in the parse error, the launcher's name for the row and its entry.
    #[test]
    fn invalid_address_errors_and_fallbacks_hold_no_token() {
        let cases = [
            // An address that does not parse.
            "https://?t=tok_fr_bad",
            // One without a host.
            "mailto:box?t=tok_fr_bad",
            // One without a port or a scheme that implies one.
            "foo://box.example.com/?t=tok_fr_bad",
        ];
        for (case, url) in cases.into_iter().enumerate() {
            let err = parse_devserver_url(url).unwrap_err();
            assert!(!err.contains("tok_fr_bad"), "case {case}: the error");
            let name = devserver_name(&plain_row("ds-fr-bad-name", url));
            assert!(!name.contains("tok_fr_bad"), "case {case}: the name");
        }
        let (_dir, _path, store, reg) = token_registry();
        seed_rows(
            &store,
            vec![plain_row("ds-fr-bad-url", "https://?t=tok_fr_bad")],
        );
        let entry = &reg.list()[0];
        assert!(!entry.host.contains("tok_fr_bad"), "the entry's host");
        assert!(!entry.url.contains("tok_fr_bad"), "the entry's address");
    }

    /// A save that fails after its rename published the new row leaves the
    /// row on disk, so its token stays in the platform store.
    #[test]
    fn add_whose_save_fails_after_publication_keeps_the_stored_token() {
        let (_dir, _path, store, reg) = token_registry();
        let id = "ds-fr-add-published";
        name_next_devserver_id_for_test(id);
        store.lock().unwrap().fail_save_for_test(true, 0);
        let err = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                token: Some("tok_fr_add_published".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert_eq!(token_ops(id), ["store"]);
        assert_eq!(stored_token(id).as_deref(), Some("tok_fr_add_published"));
        assert!(stored_row(&store, id).token_stored);
    }

    /// A save that fails with a file that then cannot be read leaves it
    /// unknown whether the row was published, so its token stays.
    #[test]
    fn add_whose_save_and_readback_fail_keeps_the_stored_token() {
        let (_dir, path, store, reg) = token_registry();
        let id = "ds-fr-add-unreadable";
        name_next_devserver_id_for_test(id);
        store.lock().unwrap().fail_save_and_readback_for_test();
        let err = reg
            .add(DevserverInput {
                host: "box.example.com".into(),
                port: 8787,
                token: Some("tok_fr_add_unreadable".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert_eq!(token_ops(id), ["store"]);
        assert_eq!(stored_token(id).as_deref(), Some("tok_fr_add_unreadable"));
        let saved: Config = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved
            .devservers
            .iter()
            .any(|d| d.id == id && d.token_stored));
    }

    /// A failed save in `remove` tears the row's connection down only when a
    /// readback shows the row gone from the file.
    #[test]
    fn remove_whose_save_fails_tears_down_only_a_row_gone_from_the_file() {
        let hooked = || {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let store = Arc::new(Mutex::new(ConfigStore::at_path(path.clone())));
            let fired: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let hook_cell: Arc<OnceLock<DevserverRemoveHook>> = Arc::new(OnceLock::new());
            let fired_for_hook = Arc::clone(&fired);
            hook_cell
                .set(Arc::new(move |id: &str| {
                    fired_for_hook.lock().unwrap().push(id.to_string());
                    tauri::async_runtime::spawn(async {})
                }))
                .ok();
            let reg = DevserverConfigRegistry::new(
                Arc::clone(&store),
                hook_cell,
                Arc::new(crate::devserver::DevserverConns::default()),
                Arc::new(Mutex::new(HashSet::new())),
                Arc::new(crate::DevserverFeed::default()),
                Arc::new(crate::gateway::GatewayManager::default()),
            );
            (dir, path, store, reg, fired)
        };

        // Before publication: the row stays, so its connection does too.
        let (_dir, _path, store, reg, fired) = hooked();
        let id = add_with_token(&reg, "box.example.com", "tok_fr_remove");
        store.lock().unwrap().fail_save_for_test(false, 0);
        let err = reg.remove(&id).unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert!(fired.lock().unwrap().is_empty());
        assert!(stored_row(&store, &id).token_stored, "the row is kept");

        // After publication: the row is gone, so its connection goes too.
        store.lock().unwrap().fail_save_for_test(true, 0);
        let err = reg.remove(&id).unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert_eq!(fired.lock().unwrap().as_slice(), &[id]);
        assert!(store.lock().unwrap().get().unwrap().devservers.is_empty());

        // An unreadable file shows nothing, so nothing is torn down.
        let (_dir, path, store, reg, fired) = hooked();
        let id = add_with_token(&reg, "box.example.com", "tok_fr_remove_unreadable");
        store.lock().unwrap().fail_save_and_readback_for_test();
        let err = reg.remove(&id).unwrap_err();
        assert!(err.contains("injected config save failure"), "{err}");
        assert!(fired.lock().unwrap().is_empty());
        let saved: Config = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            saved.devservers.is_empty(),
            "the save published the removal"
        );
    }

    // --- window geometry ---

    fn wg_input(url: &str, wireguard: Option<&str>) -> GatewayInput {
        GatewayInput {
            url: url.to_string(),
            label: None,
            wireguard: wireguard.map(str::to_string),
        }
    }

    fn plain_row(id: &str, url: &str) -> Devserver {
        Devserver {
            id: id.to_string(),
            url: url.to_string(),
            script: String::new(),
            label: String::new(),
            token: String::new(),
            token_stored: false,
            added_at: 7,
            auto_hide_control: false,
            gateway_owner: None,
            gateway_devserver_id: None,
        }
    }

    #[test]
    fn config_loads_without_gateways_field() {
        // A config.json predating gateways must still load: serde reads the
        // missing key as the empty vec.
        let raw = r#"{ "devservers": [] }"#;
        let cfg: Config = serde_json::from_str(raw).expect("load without gateways");
        assert!(cfg.gateways.is_empty());
    }

    #[test]
    fn a_missing_config_is_the_empty_objects_config() {
        // The default stands in for a missing config.json and must agree with
        // a file that predates a field: both read every serde default.
        let fresh = Config::default();
        let empty: Config = serde_json::from_str("{}").expect("an empty object is a config");
        assert_eq!(
            serde_json::to_value(&fresh).unwrap(),
            serde_json::to_value(&empty).unwrap()
        );
    }

    #[test]
    fn gateway_enabled_defaults_true() {
        // A hand-edited row without the field behaves like a fresh add.
        let raw = r#"{ "id": "gw-00000000", "url": "https://gw.chan.app" }"#;
        let gw: Gateway = serde_json::from_str(raw).expect("gateway row");
        assert!(gw.enabled);
        assert!(gw.label.is_empty());
    }

    fn test_discovery() -> crate::devserver::GatewayDiscovery {
        crate::devserver::GatewayDiscovery {
            kind: "chan-gateway".into(),
            api_version: 1,
            identity_origin: "https://gw.chan.app".into(),
            mobile_authorize_url: "https://gw.chan.app/mobile/authorize".into(),
            mobile_entry_url: "https://gw.chan.app/mobile/v1/devserver/entry".into(),
            mobile_roster_url: "https://gw.chan.app/mobile/v1/devservers".into(),
            devserver_proxy_origin: "https://proxy.chan.app".into(),
            devserver_proxy_host_depth: 2,
            wireguard: None,
        }
    }

    fn roster_row(
        owner: &str,
        id: &str,
        label: &str,
        shared: bool,
    ) -> crate::gateway::RosterDevserver {
        crate::gateway::RosterDevserver {
            owner_user_id: if owner == "alice" {
                uuid::Uuid::from_u128(1)
            } else {
                uuid::Uuid::from_u128(2)
            },
            owner: owner.to_string(),
            devserver_id: id.to_string(),
            label: label.to_string(),
            online: true,
            shared,
            proxy_origin: Some("https://p1.proxy.chan.app".to_string()),
        }
    }

    fn registry_with_gateway_roster() -> (tempfile::TempDir, DevserverConfigRegistry) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        {
            let mut guard = store.lock().unwrap();
            let cfg = Config {
                devservers: vec![plain_row("ds1", "http://box.example.com:8787")],
                gateways: vec![Gateway {
                    id: "gw-1a2b3c4d".to_string(),
                    url: "https://gw.chan.app".to_string(),
                    label: "work".to_string(),
                    enabled: true,
                    added_at: 1,
                    native_trust: Vec::new(),
                    wireguard: None,
                    wireguard_public_key: None,
                    wireguard_key_file: None,
                    wireguard_pending_enrollment: None,
                    wireguard_enrolled_key: None,
                    wireguard_enrollment: None,
                    wireguard_cleanup: None,
                    wireguard_protection: Default::default(),
                    wireguard_hosts: Vec::new(),
                }],
                ..Default::default()
            };
            guard.save(&cfg).unwrap();
        }
        let manager = Arc::new(crate::gateway::GatewayManager::default());
        manager.seed_test_runtime(
            "gw-1a2b3c4d",
            test_discovery(),
            vec![
                roster_row("alice", &"a".repeat(64), "laptop", false),
                roster_row("bob", &"b".repeat(64), "shared-box", true),
            ],
        );
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            manager,
        );
        (dir, reg)
    }

    #[test]
    fn list_appends_synthesized_gateway_rows() {
        let (_dir, reg) = registry_with_gateway_roster();
        let rows = reg.list();
        assert_eq!(rows.len(), 3, "one plain + two synthesized");
        assert!(rows.iter().all(|row| !row.rows_hidden));
        assert!(rows.iter().all(|row| row.connection_health.is_none()));
        assert_eq!(rows[0].id, "ds1");
        assert_eq!(rows[0].gateway_id, None);

        let own = &rows[1];
        assert_eq!(own.id, format!("gw:1a2b3c4d:alice:{}", "a".repeat(64)));
        assert_eq!(own.gateway_id.as_deref(), Some("gw-1a2b3c4d"));
        assert_eq!(own.gateway_url, "https://gw.chan.app");
        assert!(!own.shared);
        assert!(!own.native_trust_required);
        assert_eq!(own.label, "laptop");
        assert_eq!(own.status, DevserverStatus::Disconnected);
        assert!(!own.has_token);
        assert!(own.script.is_empty());
        assert_eq!(own.host, "gw.chan.app");

        let shared = &rows[2];
        assert_eq!(shared.id, format!("gw:1a2b3c4d:bob:{}", "b".repeat(64)));
        assert!(shared.shared);
        assert!(shared.native_trust_required);

        // Trust is the exact full tuple under this gateway. Once persisted it
        // survives a fresh config read and only that shared row flips.
        assert!(set_native_trust(
            &reg.store,
            "gw-1a2b3c4d",
            uuid::Uuid::from_u128(2),
            "bob",
            &"b".repeat(64),
            true,
        )
        .unwrap());
        assert!(
            !set_native_trust(
                &reg.store,
                "gw-1a2b3c4d",
                uuid::Uuid::from_u128(2),
                "bob",
                &"b".repeat(64),
                true,
            )
            .unwrap(),
            "re-grant is idempotent"
        );
        let trusted = reg.list();
        assert!(!trusted[1].native_trust_required);
        assert!(!trusted[2].native_trust_required);
        assert_eq!(
            reg.store.lock().unwrap().get().unwrap().gateways[0]
                .native_trust
                .len(),
            1,
            "idempotent grant persists one exact record"
        );

        // Deterministic across calls while nothing changes.
        assert_eq!(reg.list(), trusted);
        assert!(set_native_trust(
            &reg.store,
            "gw-1a2b3c4d",
            uuid::Uuid::from_u128(2),
            "bob",
            &"b".repeat(64),
            false,
        )
        .unwrap());
        assert!(reg.list()[2].native_trust_required);
    }

    /// Both row builders say when the feed hides the rows of a connection
    /// the app holds, and neither does for a down mark on a connection it
    /// does not hold.
    #[test]
    fn both_row_builders_say_when_a_held_connections_rows_are_hidden() {
        let (_dir, reg) = registry_with_gateway_roster();
        let rows = reg.list();
        let (plain, rostered, answering) =
            (rows[0].id.clone(), rows[1].id.clone(), rows[2].id.clone());
        assert!(rows.iter().all(|row| !row.rows_hidden));
        for id in [&plain, &rostered] {
            assert!(reg.feed.set_down(id, true));
        }
        assert!(
            reg.list().iter().all(|row| !row.rows_hidden),
            "rows read hidden for a connection the app does not hold"
        );
        for id in [&plain, &rostered, &answering] {
            reg.conns.set(
                id.clone(),
                crate::devserver::DevserverConn {
                    https: false,
                    host: "127.0.0.1".into(),
                    port: 8787,
                    token: "tok".into(),
                    name: "box".into(),
                    gateway: None,
                },
            );
        }
        let rows = reg.list();
        assert!(rows[0].rows_hidden, "the configured row");
        assert!(rows[1].rows_hidden, "the rostered row");
        assert!(!rows[2].rows_hidden, "a held connection that is not down");
        assert!(reg.feed.set_down(&plain, false));
        assert!(!reg.list()[0].rows_hidden);
        reg.conns.remove(&rostered);
        assert!(!reg.list()[1].rows_hidden);
    }

    #[test]
    fn synthesized_status_maps_conn_and_roster_online_three_ways() {
        // conn live -> Connected; no conn + online -> Disconnected; no conn
        // + offline -> Unreachable (the lost dot as a pre-connect signal).
        // Gateway-level trouble never reaches row status.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        {
            let cfg = Config {
                gateways: vec![Gateway {
                    id: "gw-1a2b3c4d".to_string(),
                    url: "https://gw.chan.app".to_string(),
                    label: String::new(),
                    enabled: true,
                    added_at: 1,
                    native_trust: Vec::new(),
                    wireguard: None,
                    wireguard_public_key: None,
                    wireguard_key_file: None,
                    wireguard_pending_enrollment: None,
                    wireguard_enrolled_key: None,
                    wireguard_enrollment: None,
                    wireguard_cleanup: None,
                    wireguard_protection: Default::default(),
                    wireguard_hosts: Vec::new(),
                }],
                ..Default::default()
            };
            store.lock().unwrap().save(&cfg).unwrap();
        }
        let manager = Arc::new(crate::gateway::GatewayManager::default());
        let mut offline = roster_row("alice", &"b".repeat(64), "dark-box", false);
        offline.online = false;
        manager.seed_test_runtime(
            "gw-1a2b3c4d",
            test_discovery(),
            vec![
                roster_row("alice", &"a".repeat(64), "laptop", false),
                offline,
            ],
        );
        let conns = Arc::new(crate::devserver::DevserverConns::default());
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::clone(&conns),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            manager,
        );
        let rows = reg.list();
        assert_eq!(
            rows[0].status,
            DevserverStatus::Disconnected,
            "online, no conn"
        );
        assert_eq!(
            rows[1].status,
            DevserverStatus::Unreachable,
            "offline, no conn"
        );
        // A live conn wins over the roster bit.
        conns.set(
            rows[0].id.clone(),
            crate::devserver::DevserverConn {
                https: false,
                host: "alice--aaaaaaaaaaaa.p1.proxy.chan.app".to_string(),
                port: 443,
                token: String::new(),
                name: "laptop".to_string(),
                gateway: None,
            },
        );
        assert_eq!(
            reg.list()[0].status,
            DevserverStatus::Connected,
            "conn live"
        );
    }

    #[test]
    fn update_and_remove_answer_missing_for_synthesized_ids() {
        // Synthesized rows carry no local config: the route layer must 404
        // mutations, which the registry signals out-of-band.
        let (_dir, reg) = registry_with_gateway_roster();
        let synth = format!("gw:1a2b3c4d:alice:{}", "a".repeat(64));
        let update = reg.update(
            &synth,
            DevserverInput {
                url: None,
                host: "box.example.com".into(),
                port: 8787,
                label: None,
                script: None,
                token: None,
                clear_token: false,
                auto_hide_control: false,
            },
        );
        assert_eq!(update, Ok(None));
        assert_eq!(reg.remove(&synth), Ok(false));
        // And the synthesized rows are untouched by the attempts.
        assert_eq!(reg.list().len(), 3);
    }

    #[test]
    fn gateway_registry_add_normalizes_dedups_and_mints_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(GatewayInput {
                url: "https://GW.chan.app/consent?pick=1".to_string(),
                label: Some("  work  ".to_string()),
                wireguard: None,
            })
            .expect("add");
        assert_eq!(added.url, "https://gw.chan.app");
        assert_eq!(added.label, "work");
        assert!(added.enabled);
        assert_eq!(added.status, GatewayStatus::Disconnected);
        // The minted id is gw- + 8 lowercase hex (the synthesized-row id
        // charset depends on it).
        let hex = added.id.strip_prefix("gw-").expect("gw- prefix");
        assert_eq!(hex.len(), 8);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        // Same origin (different noise) is a dup.
        let err = reg
            .add(GatewayInput {
                url: "https://gw.chan.app/other".to_string(),
                label: None,
                wireguard: None,
            })
            .expect_err("dup origin");
        assert!(err.contains("already configured"), "{err}");
        // Non-http(s) is rejected.
        assert!(reg
            .add(GatewayInput {
                url: "ftp://gw.chan.app".to_string(),
                label: None,
                wireguard: None,
            })
            .is_err());
        assert_eq!(reg.list().len(), 1);
    }

    #[test]
    fn gateway_registry_update_renames_and_keeps_the_url_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(GatewayInput {
                url: "https://gw.chan.app".to_string(),
                label: Some("work".to_string()),
                wireguard: None,
            })
            .expect("add");
        // Rename: label is full-replace (trimmed), echoing the stored URL back
        // is fine, and the new label persists in the config store.
        let updated = reg
            .update(
                &added.id,
                GatewayInput {
                    url: "https://gw.chan.app".to_string(),
                    label: Some("  prod  ".to_string()),
                    wireguard: None,
                },
            )
            .expect("update")
            .expect("row exists");
        assert_eq!(updated.id, added.id);
        assert_eq!(updated.url, "https://gw.chan.app");
        assert_eq!(updated.label, "prod");
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].label, "prod");
        // An empty url means keep; an absent label clears (the badge derives
        // from the URL host again).
        let cleared = reg
            .update(
                &added.id,
                GatewayInput {
                    url: String::new(),
                    label: None,
                    wireguard: None,
                },
            )
            .expect("update")
            .expect("row exists");
        assert_eq!(cleared.url, "https://gw.chan.app");
        assert_eq!(cleared.label, "");
        // A different origin is refused: the URL is identity (remove + re-add
        // is the origin-change path) and the stored row stays untouched.
        let err = reg
            .update(
                &added.id,
                GatewayInput {
                    url: "https://other.example".to_string(),
                    label: Some("x".to_string()),
                    wireguard: None,
                },
            )
            .expect_err("url change refused");
        assert!(err.contains("immutable"), "{err}");
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].url, "https://gw.chan.app");
        assert_eq!(cfg.gateways[0].label, "");
        // Same origin with URL noise still counts as a match (normalized).
        assert!(reg
            .update(
                &added.id,
                GatewayInput {
                    url: "https://GW.chan.app/consent?pick=1".to_string(),
                    label: Some("noisy".to_string()),
                    wireguard: None,
                },
            )
            .expect("update")
            .is_some());
        // Unknown id: None, nothing changes.
        assert_eq!(
            reg.update(
                "gw-deadbeef",
                GatewayInput {
                    url: String::new(),
                    label: None,
                    wireguard: None,
                },
            ),
            Ok(None)
        );
    }

    #[test]
    fn gateway_registry_remove_fires_hook_and_reports_missing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let hook_cell: Arc<OnceLock<GatewayRemoveHook>> = Arc::new(OnceLock::new());
        let removed_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&removed_ids);
        hook_cell
            .set(Arc::new(move |id: &str| {
                sink.lock().unwrap().push(id.to_string());
            }))
            .ok()
            .expect("hook installs once");
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&hook_cell),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        assert_eq!(reg.remove("gw-deadbeef"), Ok(false));
        assert!(removed_ids.lock().unwrap().is_empty());
        let added = reg
            .add(GatewayInput {
                url: "https://gw.chan.app".to_string(),
                label: None,
                wireguard: None,
            })
            .expect("add");
        assert_eq!(reg.remove(&added.id), Ok(true));
        assert_eq!(*removed_ids.lock().unwrap(), vec![added.id]);
        assert!(reg.list().is_empty());
    }

    #[test]
    fn gateway_wireguard_path_round_trips_and_an_old_row_reads() {
        // A row written before the field reads with none, and writes none
        // back, so a downgrade reads the same file.
        let old: Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-1a2b3c4d",
            "url": "https://gw.chan.app"
        }))
        .unwrap();
        assert_eq!(old.wireguard, None);
        let text = serde_json::to_string(&old).unwrap();
        assert!(!text.contains("wireguard"), "{text}");
        let with: Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-1a2b3c4d",
            "url": "https://gw.chan.app",
            "wireguard": "/home/u/wg/chan.conf"
        }))
        .unwrap();
        assert_eq!(
            with.wireguard.as_deref(),
            Some(std::path::Path::new("/home/u/wg/chan.conf"))
        );
        let text = serde_json::to_string(&with).unwrap();
        assert!(
            text.contains("\"wireguard\":\"/home/u/wg/chan.conf\""),
            "{text}"
        );
        let back: Gateway = serde_json::from_str(&text).unwrap();
        assert_eq!(back, with);
    }

    /// A 32-byte key as `wg genkey` prints one; it stands in for the
    /// private key every refusal below must not echo.
    const WG_PRIVATE_KEY: &str = "yAnz5TF+lXXJte14tji3zlMNq+hd2rYUIgJBgB3fBmk=";
    const WG_PEER_KEY: &str = "xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=";

    fn wg_text() -> String {
        format!(
            "[Interface]\nPrivateKey = {WG_PRIVATE_KEY}\nAddress = 10.7.0.2/32\n\
             [Peer]\nPublicKey = {WG_PEER_KEY}\nEndpoint = 192.0.2.1:51820\n\
             AllowedIPs = 10.7.0.1/32\n"
        )
    }

    /// An owner-only wg-quick file named `name` under `dir`.
    fn wg_file(dir: &std::path::Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    /// Registry-only fixture over a config holding `gateways`. Transport
    /// publication has separate tests with an attached fabric.
    async fn gateway_registry_over(
        dir: &std::path::Path,
        gateways: Vec<Gateway>,
    ) -> (Arc<Mutex<ConfigStore>>, GatewayConfigRegistry) {
        let store = Arc::new(Mutex::new(ConfigStore::at_path(dir.join("config.json"))));
        if !gateways.is_empty() {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways = gateways.clone();
            guard.save(&cfg).unwrap();
        }
        let manager = Arc::new(crate::gateway::GatewayManager::default());
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::clone(&manager),
        );
        (store, reg)
    }

    #[tokio::test]
    async fn gateway_registry_add_and_update_read_the_wireguard_file_and_refuse_a_bad_one() {
        let dir = tempfile::tempdir().unwrap();
        let (store, reg) = gateway_registry_over(dir.path(), Vec::new()).await;
        let good = wg_file(dir.path(), "good.conf", &wg_text());
        let bad_line = wg_file(
            dir.path(),
            "bad.conf",
            &wg_text().replace("10.7.0.2/32", "nowhere"),
        );
        let url = "https://gw.chan.app";

        // A bad file is refused with the reader's message, the path, the
        // line and the key and never the private key, and nothing is stored.
        let err = reg
            .add(wg_input(url, Some(bad_line.to_str().unwrap())))
            .expect_err("a bad line is refused");
        assert!(err.contains(&bad_line.display().to_string()), "{err}");
        assert!(err.contains("line 3"), "{err}");
        assert!(err.contains("Address"), "{err}");
        assert!(!err.contains(WG_PRIVATE_KEY), "{err}");
        assert!(reg.list().is_empty());
        // So are a relative path and a missing file.
        let err = reg
            .add(wg_input(url, Some("wg/chan.conf")))
            .expect_err("a relative path is refused");
        assert!(err.contains("absolute"), "{err}");
        let missing = dir.path().join("absent.conf");
        let err = reg
            .add(wg_input(url, Some(missing.to_str().unwrap())))
            .expect_err("a missing file is refused");
        assert!(err.contains(&missing.display().to_string()), "{err}");
        assert!(reg.list().is_empty());

        // A good file is stored as given and trimmed.
        let added = reg
            .add(wg_input(url, Some(&format!("  {}  ", good.display()))))
            .expect("add");
        assert_eq!(added.wireguard.as_deref(), good.to_str());
        // This registry has no installed runtime fabric.
        assert_eq!(added.wireguard_status, None);
        assert_eq!(added.last_error, None);
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].wireguard.as_deref(), Some(good.as_path()));

        // Update refuses a bad file and keeps the stored one.
        let err = reg
            .update(&added.id, wg_input(url, Some(bad_line.to_str().unwrap())))
            .expect_err("a bad line is refused on update");
        assert!(err.contains("line 3"), "{err}");
        assert!(!err.contains(WG_PRIVATE_KEY), "{err}");
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].wireguard.as_deref(), Some(good.as_path()));
        // A blank, like an absent one, clears it, and the file loses the key.
        let cleared = reg
            .update(&added.id, wg_input("", Some("  ")))
            .expect("update")
            .expect("row exists");
        assert_eq!(cleared.wireguard, None);
        assert_eq!(cleared.wireguard_status, None);
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].wireguard, None);
        let text = fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(!text.contains("\"wireguard\":"), "{text}");
        assert!(text.contains("wireguard_protection"), "{text}");
    }

    /// A gateway's discovery document on a loopback listener, carrying
    /// `wireguard` when given: its origin and its server.
    async fn discovery_stub(
        wireguard: Option<serde_json::Value>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let o = origin.clone();
        let app = axum::Router::new().route(
            "/.well-known/chan-gateway",
            axum::routing::get(move || {
                let o = o.clone();
                let wireguard = wireguard.clone();
                async move {
                    let mut doc = serde_json::json!({
                        "kind": "chan-gateway",
                        "api_version": 1,
                        "identity_origin": o,
                        "mobile_authorize_url": format!("{o}/mobile/authorize"),
                        "mobile_entry_url": format!("{o}/mobile/v1/devserver/entry"),
                        "mobile_roster_url": format!("{o}/mobile/v1/devservers"),
                        "devserver_proxy_origin": "https://proxy.chan.app",
                        "devserver_proxy_host_depth": 2,
                    });
                    if let Some(entry) = wireguard {
                        doc["wireguard"] = entry;
                    }
                    axum::Json(doc)
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, server)
    }

    /// A config store under `home` as the desktop lays it out
    /// (`desktop/config.json`) holding one gateway row `id` at `url`.
    fn store_with_gateway(home: &Path, id: &str, url: &str) -> Arc<Mutex<ConfigStore>> {
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            home.join("desktop").join("config.json"),
        )));
        let mut guard = store.lock().unwrap();
        let mut cfg = guard.get().unwrap();
        cfg.gateways.push(Gateway {
            id: id.to_string(),
            url: url.to_string(),
            label: String::new(),
            enabled: true,
            added_at: 0,
            native_trust: Vec::new(),
            wireguard: None,
            wireguard_public_key: None,
            wireguard_key_file: None,
            wireguard_pending_enrollment: None,
            wireguard_enrolled_key: None,
            wireguard_enrollment: None,
            wireguard_cleanup: None,
            wireguard_protection: Default::default(),
            wireguard_hosts: Vec::new(),
        });
        guard.save(&cfg).unwrap();
        drop(guard);
        store
    }

    fn stored_gateway(store: &Arc<Mutex<ConfigStore>>, id: &str) -> Gateway {
        store
            .lock()
            .unwrap()
            .get()
            .unwrap()
            .gateway(id)
            .unwrap()
            .clone()
    }

    /// The public key the private key in `path` derives, base64.
    fn public_of_key_file(path: &Path) -> String {
        use base64::Engine;
        let text = fs::read_to_string(path).unwrap();
        let bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
            .decode(text.trim_end())
            .unwrap()
            .try_into()
            .unwrap();
        let secret = chan_wireguard::x25519::StaticSecret::from(bytes);
        base64::engine::general_purpose::STANDARD
            .encode(chan_wireguard::x25519::PublicKey::from(&secret).as_bytes())
    }

    fn enrolled_parameters(key_file: PathBuf) -> WireguardEnrollment {
        WireguardEnrollment {
            key_file,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(25),
            ingresses: vec![WireguardIngress {
                id: "p1".into(),
                endpoint: "192.0.2.1:51820".into(),
                public_key: WG_PEER_KEY.into(),
                hosts: Vec::new(),
            }],
        }
    }

    #[test]
    fn managed_key_references_survive_relocated_config_and_files() {
        let id = "gw-relocation";
        for case in [
            "immutable",
            "distinct-pending",
            "legacy-implicit",
            "legacy-explicit",
        ] {
            let mut home = tempfile::tempdir().unwrap();
            let store = store_with_gateway(home.path(), id, "https://gw.example.test");
            let (
                selected_name,
                enrolled_name,
                selected_public,
                enrolled_public,
                config_bytes,
                pending,
            ) = {
                let mut guard = store.lock().unwrap();
                let dir = guard.wireguard_dir();
                let enrolled = crate::wireguard_keys::generate(&dir, id).unwrap();
                let mut enrolled_path = enrolled.path;
                if case.starts_with("legacy") {
                    let legacy = crate::wireguard_keys::key_path(&dir, id);
                    fs::rename(&enrolled_path, &legacy).unwrap();
                    enrolled_path = legacy;
                }
                let (selected_path, selected_public) = if case == "distinct-pending" {
                    let selected = crate::wireguard_keys::generate(&dir, id).unwrap();
                    (selected.path, selected.public_key)
                } else {
                    (enrolled_path.clone(), enrolled.public_key.clone())
                };
                let pending = (case == "distinct-pending").then(|| PendingEnrollment {
                    attempt_id: "in-flight".into(),
                    public_key: selected_public.clone(),
                });
                let mut cfg = guard.get().unwrap();
                let row = &mut cfg.gateways[0];
                row.wireguard_key_file = (case != "legacy-implicit").then(|| selected_path.clone());
                row.wireguard_public_key = Some(selected_public.clone());
                row.wireguard_enrolled_key = Some(enrolled.public_key.clone());
                row.wireguard_enrollment = Some(enrolled_parameters(enrolled_path.clone()));
                row.wireguard_pending_enrollment = pending.clone();
                guard.save(&cfg).unwrap();
                assert_eq!(
                    cfg.gateways[0]
                        .wireguard_enrollment
                        .as_ref()
                        .unwrap()
                        .key_file,
                    enrolled_path
                );
                (
                    selected_path.file_name().unwrap().to_owned(),
                    enrolled_path.file_name().unwrap().to_owned(),
                    selected_public,
                    enrolled.public_key,
                    fs::read(&guard.path).unwrap(),
                    pending,
                )
            };
            for _ in 0..2 {
                let moved = tempfile::tempdir().unwrap();
                let next_config = moved.path().join("desktop/config.json");
                let next_dir = moved.path().join("desktop/wireguard");
                fs::create_dir_all(&next_dir).unwrap();
                fs::copy(home.path().join("desktop/config.json"), &next_config).unwrap();
                for entry in fs::read_dir(home.path().join("desktop/wireguard")).unwrap() {
                    let source = entry.unwrap().path();
                    let destination = next_dir.join(source.file_name().unwrap());
                    fs::copy(&source, &destination).unwrap();
                    assert_eq!(fs::read(&source).unwrap(), fs::read(&destination).unwrap());
                }
                home.close().unwrap();
                home = moved;
                let mut reopened = ConfigStore::at_path(next_config.clone());
                let cfg = reopened.get().unwrap();
                let row = &cfg.gateways[0];
                let selected = crate::wireguard_keys::selected_path(&next_dir, row).unwrap();
                assert_eq!(selected, next_dir.join(&selected_name), "{case}");
                assert_eq!(public_of_key_file(&selected), selected_public);
                let enrollment = row.wireguard_enrollment.as_ref().unwrap();
                assert_eq!(enrollment.key_file, next_dir.join(&enrolled_name));
                assert_eq!(public_of_key_file(&enrollment.key_file), enrolled_public);
                assert!(enrollment.configs(&enrolled_public).is_ok());
                assert_eq!(row.wireguard_pending_enrollment, pending);
                assert!(!owned_gateway_keys(&next_dir, row).is_empty());
                assert_eq!(
                    fs::read(&next_config).unwrap(),
                    config_bytes,
                    "read must not rewrite"
                );
                reopened.save(&cfg).unwrap();
                assert_eq!(fs::read(&next_config).unwrap(), config_bytes);
            }
            let encoded: serde_json::Value = serde_json::from_slice(&config_bytes).unwrap();
            let row = &encoded["gateways"][0];
            if case == "legacy-implicit" {
                assert!(row.get("wireguard_key_file").is_none());
            } else {
                assert_eq!(row["wireguard_key_file"], selected_name.to_str().unwrap());
            }
            assert_eq!(
                row["wireguard_enrollment"]["key_file"],
                enrolled_name.to_str().unwrap()
            );
        }
    }

    #[test]
    fn key_reference_codec_preserves_unmanaged_and_manual_paths() {
        let home = tempfile::tempdir().unwrap();
        let id = "gw-relocation";
        let store = store_with_gateway(home.path(), id, "https://gw.example.test");
        let mut guard = store.lock().unwrap();
        let dir = guard.wireguard_dir();
        let managed = dir.join(format!("{id}.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.key"));
        let references = [
            PathBuf::from("/old-container/desktop/wireguard/gw-relocation.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.key"),
            PathBuf::from("/arbitrary/gw-relocation.key"),
            PathBuf::from("manual.key"),
            PathBuf::from("../gw-relocation.key"),
            PathBuf::from("./gw-relocation.key"),
            PathBuf::from("nested/gw-relocation.key"),
            PathBuf::from("nested//gw-relocation.key"),
            PathBuf::from("gw-relocation.key/"),
            PathBuf::from("gw-relocation.key//"),
            PathBuf::from("gw-other.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.key"),
            PathBuf::from("gw-relocation.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA.key"),
            PathBuf::from("gw-relocation.aaaa.key"),
            dir.join("nested/gw-relocation.key"),
            dir.join("./gw-relocation.key"),
            dir.join("gw-relocation.key/"),
            dir.join("manual.key"),
        ];
        for reference in references {
            let mut cfg = guard.get().unwrap();
            let row = &mut cfg.gateways[0];
            row.wireguard_key_file = Some(reference.clone());
            row.wireguard_enrollment = Some(enrolled_parameters(reference.clone()));
            row.wireguard = Some(managed.clone());
            row.wireguard_cleanup = Some(WireguardCleanup {
                path: managed.clone(),
                sha256: "owned-by-another-operation".into(),
            });
            guard.save(&cfg).unwrap();
            let actual = guard.get().unwrap().gateways.remove(0);
            assert_eq!(actual.wireguard_key_file.as_ref(), Some(&reference));
            assert_eq!(
                actual.wireguard_enrollment.as_ref().unwrap().key_file,
                reference
            );
            assert_eq!(actual.wireguard.as_ref(), Some(&managed));
            assert_eq!(actual.wireguard_cleanup.as_ref().unwrap().path, managed);
            let encoded: serde_json::Value =
                serde_json::from_slice(&fs::read(&guard.path).unwrap()).unwrap();
            assert_eq!(
                encoded["gateways"][0]["wireguard_key_file"],
                reference.to_str().unwrap()
            );
            assert_eq!(
                encoded["gateways"][0]["wireguard_enrollment"]["key_file"],
                reference.to_str().unwrap()
            );
            assert_eq!(
                encoded["gateways"][0]["wireguard"],
                managed.to_str().unwrap()
            );
        }
    }

    #[test]
    fn current_absolute_keys_remain_usable_and_symlinks_are_not_owned() {
        let home = tempfile::tempdir().unwrap();
        let id = "gw-relocation";
        let store = store_with_gateway(home.path(), id, "https://gw.example.test");
        let mut guard = store.lock().unwrap();
        let dir = guard.wireguard_dir();
        let key = crate::wireguard_keys::generate(&dir, id).unwrap();
        let mut cfg = guard.get().unwrap();
        cfg.gateways[0].wireguard_key_file = Some(key.path.clone());
        cfg.gateways[0].wireguard_public_key = Some(key.public_key.clone());
        cfg.gateways[0].wireguard_enrolled_key = Some(key.public_key.clone());
        cfg.gateways[0].wireguard_enrollment = Some(enrolled_parameters(key.path.clone()));
        fs::write(&guard.path, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
        let reopened = guard.get().unwrap();
        assert_eq!(
            reopened.gateways[0].wireguard_key_file.as_ref(),
            Some(&key.path)
        );
        assert!(reopened.gateways[0]
            .wireguard_enrollment
            .as_ref()
            .unwrap()
            .configs(&key.public_key)
            .is_ok());
        guard.save(&reopened).unwrap();
        let encoded: serde_json::Value =
            serde_json::from_slice(&fs::read(&guard.path).unwrap()).unwrap();
        assert_eq!(
            encoded["gateways"][0]["wireguard_key_file"],
            key.path.file_name().unwrap().to_str().unwrap()
        );
        #[cfg(unix)]
        {
            let link = dir.join(format!("{id}.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.key"));
            std::os::unix::fs::symlink(&key.path, &link).unwrap();
            cfg.gateways[0].wireguard_key_file = Some(link.clone());
            cfg.gateways[0]
                .wireguard_enrollment
                .as_mut()
                .unwrap()
                .key_file = link.clone();
            guard.save(&cfg).unwrap();
            let reopened = guard.get().unwrap();
            assert!(owned_gateway_keys(&dir, &reopened.gateways[0]).is_empty());
            assert!(link.is_symlink());
            assert!(key.path.is_file());
        }
    }

    fn wireguard_entry() -> serde_json::Value {
        serde_json::json!({"endpoint": "wg.chan.app:51820", "public_key": WG_PEER_KEY, "mobile_enrollment": true})
    }

    #[tokio::test]
    async fn generate_wireguard_key_writes_the_key_and_stores_its_public_half() {
        let (origin, server) = discovery_stub(Some(wireguard_entry())).await;
        let home = tempfile::tempdir().unwrap();
        let id = "gw-1a2b3c4d";
        let store = store_with_gateway(home.path(), id, &origin);
        let manager = crate::gateway::GatewayManager::default();
        let fabric = crate::wireguard::Fabric::bind().await.unwrap();
        fabric.set_capability(Ok(()));
        assert!(manager.fabric.set(fabric).is_ok());
        let WireguardKeyOutcome::Generated(entry) =
            generate_wireguard_key(&store, &manager, id).await.unwrap()
        else {
            panic!("a gateway that enrolls peers gets a key");
        };
        let dir = home.path().join("desktop").join("wireguard");
        let key_file = stored_gateway(&store, id).wireguard_key_file.unwrap();
        let public = public_of_key_file(&key_file);
        assert_eq!(entry.wireguard_public_key.as_deref(), Some(public.as_str()));
        assert!(!entry.wireguard_enrolled);
        assert_eq!(
            stored_gateway(&store, id).wireguard_public_key.as_deref(),
            Some(public.as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&key_file), 0o600);
        }
        // The private key is in its file and nowhere in the config.
        let private = fs::read_to_string(&key_file).unwrap();
        let private = private.trim_end();
        let config = fs::read_to_string(home.path().join("desktop").join("config.json")).unwrap();
        assert!(config.contains(&public), "the control finds the public key");
        assert!(!config.contains(private));

        // A new selection preserves the enrolled file and requires sign-in.
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways[0].wireguard_enrolled_key = Some(public.clone());
            cfg.gateways[0].wireguard_enrollment = Some(WireguardEnrollment {
                key_file: key_file.clone(),
                addresses: vec!["10.7.0.2/32".into()],
                allowed_ips: vec!["10.7.0.1/32".into()],
                persistent_keepalive: None,
                ingresses: vec![WireguardIngress {
                    id: "p1".into(),
                    endpoint: "wg.chan.app:51820".into(),
                    public_key: WG_PEER_KEY.into(),
                    hosts: Vec::new(),
                }],
            });
            guard.save(&cfg).unwrap();
        }
        let gw = stored_gateway(&store, id);
        assert!(entry_from_gateway(&gw, None, None).wireguard_enrolled);
        let WireguardKeyOutcome::Generated(again) =
            generate_wireguard_key(&store, &manager, id).await.unwrap()
        else {
            panic!("generating again answers the row");
        };
        let selected = stored_gateway(&store, id).wireguard_key_file.unwrap();
        let replaced = public_of_key_file(&selected);
        assert_eq!(public_of_key_file(&key_file), public);
        assert_ne!(replaced, public);
        assert_eq!(
            again.wireguard_public_key.as_deref(),
            Some(replaced.as_str())
        );
        assert!(!again.wireguard_enrolled);
        let gw = stored_gateway(&store, id);
        assert_eq!(gw.wireguard_public_key.as_deref(), Some(replaced.as_str()));
        assert_eq!(gw.wireguard_enrolled_key.as_deref(), Some(public.as_str()));

        // Removal deletes owned selected/enrolled keys, never a manual file.
        let conf = crate::wireguard_keys::conf_path(&dir, id);
        fs::write(&conf, "client file").unwrap();
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        assert!(reg.remove(id).unwrap());
        assert!(!key_file.exists());
        assert!(!selected.exists());
        assert!(conf.exists());
        server.abort();
    }

    /// A generated key's directory is kept out of device backups.
    #[test]
    fn generate_wireguard_key_excludes_the_key_directory_from_backups() {
        let fake = std::sync::Arc::new(crate::platform::FakePlatform::default());
        let home = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        crate::platform::with_test_platform(fake.clone(), || {
            runtime.block_on(async {
                let (origin, _server) = discovery_stub(Some(wireguard_entry())).await;
                let id = "gw-1a2b3c4d";
                let store = store_with_gateway(home.path(), id, &origin);
                let manager = crate::gateway::GatewayManager::default();
                let fabric = crate::wireguard::Fabric::bind().await.unwrap();
                fabric.set_capability(Ok(()));
                assert!(manager.fabric.set(fabric).is_ok());
                assert!(matches!(
                    generate_wireguard_key(&store, &manager, id).await.unwrap(),
                    WireguardKeyOutcome::Generated(_)
                ));
            })
        });
        let dir = home.path().join("desktop").join("wireguard");
        assert_eq!(
            fake.calls.lock().unwrap().as_slice(),
            [format!("exclude-from-backup:{}", dir.display())]
        );
    }

    #[tokio::test]
    async fn generate_wireguard_key_refuses_a_gateway_that_enrolls_no_peers() {
        let (origin, server) = discovery_stub(None).await;
        let home = tempfile::tempdir().unwrap();
        let store = store_with_gateway(home.path(), "gw-1a2b3c4d", &origin);
        let manager = crate::gateway::GatewayManager::default();
        let outcome = generate_wireguard_key(&store, &manager, "gw-1a2b3c4d").await;
        assert!(
            matches!(outcome, Ok(WireguardKeyOutcome::NotOffered)),
            "{outcome:?}"
        );
        assert!(!home.path().join("desktop").join("wireguard").exists());
        assert_eq!(
            stored_gateway(&store, "gw-1a2b3c4d").wireguard_public_key,
            None
        );
        // An unknown id is not found, before any discovery.
        let outcome = generate_wireguard_key(&store, &manager, "gw-ghost0000").await;
        assert!(
            matches!(outcome, Ok(WireguardKeyOutcome::NotFound)),
            "{outcome:?}"
        );
        server.abort();

        // A discovery that fails writes nothing either and says why.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server =
            tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        let store = store_with_gateway(home.path(), "gw-1a2b3c4d", &origin);
        let err = generate_wireguard_key(&store, &manager, "gw-1a2b3c4d")
            .await
            .expect_err("a failed discovery is an error");
        assert!(err.starts_with("gateway discovery failed: "), "{err}");
        assert!(err.contains("404"), "{err}");
        assert!(!home.path().join("desktop").join("wireguard").exists());
        server.abort();
    }

    #[test]
    fn gateway_row_writes_its_enrollment_fields_only_when_set() {
        // A row from before the fields reads with them empty.
        let old: Gateway = serde_json::from_str(
            r#"{"id":"gw-1a2b3c4d","url":"https://gw.chan.app","wireguard":"/w/a.conf"}"#,
        )
        .unwrap();
        assert_eq!(old.wireguard_public_key, None);
        assert_eq!(old.wireguard_enrolled_key, None);
        assert!(old.wireguard_hosts.is_empty());
        assert!(old.wireguard_cleanup.is_none());
        // A row without a key writes none of them.
        let json = serde_json::to_value(&old).unwrap();
        for key in [
            "wireguard_public_key",
            "wireguard_enrolled_key",
            "wireguard_hosts",
            "wireguard_cleanup",
        ] {
            assert!(json.get(key).is_none(), "{key} in {json}");
        }
        // A row with them round-trips.
        let mut row = old;
        row.wireguard_public_key = Some(WG_PEER_KEY.to_string());
        row.wireguard_enrolled_key = Some(WG_PEER_KEY.to_string());
        row.wireguard_hosts = vec![
            WireguardHost {
                name: "proxy.chan.app".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            },
            WireguardHost {
                name: "*.proxy.chan.app".into(),
                addresses: vec!["10.7.0.1".parse().unwrap(), "fd00:7::1".parse().unwrap()],
            },
        ];
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(
            json["wireguard_hosts"],
            serde_json::json!([
                {"name": "proxy.chan.app", "addresses": ["10.7.0.1"]},
                {"name": "*.proxy.chan.app", "addresses": ["10.7.0.1", "fd00:7::1"]},
            ])
        );
        let back: Gateway = serde_json::from_value(json).unwrap();
        assert_eq!(back, row);
    }

    #[test]
    fn gateway_entry_reads_enrolled_only_for_the_current_key() {
        let mut gw: Gateway =
            serde_json::from_str(r#"{"id":"gw-1a2b3c4d","url":"https://gw.chan.app"}"#).unwrap();
        let entry = entry_from_gateway(&gw, None, None);
        assert_eq!(entry.wireguard_public_key, None);
        assert!(!entry.wireguard_enrolled);
        gw.wireguard_public_key = Some(WG_PEER_KEY.to_string());
        let entry = entry_from_gateway(&gw, None, None);
        assert_eq!(entry.wireguard_public_key.as_deref(), Some(WG_PEER_KEY));
        assert!(
            !entry.wireguard_enrolled,
            "a key never sent is not enrolled"
        );
        gw.wireguard_enrolled_key = Some(WG_PEER_KEY.to_string());
        assert!(entry_from_gateway(&gw, None, None).wireguard_enrolled);
        gw.wireguard_enrolled_key = Some(WG_PRIVATE_KEY.to_string());
        assert!(
            !entry_from_gateway(&gw, None, None).wireguard_enrolled,
            "another key enrolled is not this one"
        );
        // An enrolled key with no current key is not an enrollment.
        gw.wireguard_public_key = None;
        assert!(!entry_from_gateway(&gw, None, None).wireguard_enrolled);
    }

    #[test]
    fn clearing_the_file_drops_the_host_map_and_the_enrolled_key() {
        let home = tempfile::tempdir().unwrap();
        let a = wg_file(home.path(), "a.conf", &wg_text());
        let b = wg_file(home.path(), "b.conf", &wg_text());
        let id = "gw-1a2b3c4d";
        let store = store_with_gateway(home.path(), id, "https://gw.chan.app");
        let enrolled = |file: &Path| {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let gw = &mut cfg.gateways[0];
            gw.wireguard = Some(file.to_path_buf());
            gw.wireguard_public_key = Some(WG_PEER_KEY.to_string());
            gw.wireguard_enrolled_key = Some(WG_PEER_KEY.to_string());
            gw.wireguard_hosts = vec![WireguardHost {
                name: "proxy.chan.app".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }];
            guard.save(&cfg).unwrap();
        };
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        // A save that keeps the file keeps the enrollment.
        enrolled(&a);
        let kept = reg
            .update(id, wg_input("", Some(a.to_str().unwrap())))
            .unwrap()
            .unwrap();
        assert!(kept.wireguard_enrolled);
        assert_eq!(stored_gateway(&store, id).wireguard_hosts.len(), 1);
        // Another file drops the map and keeps the enrolled key.
        let moved = reg
            .update(id, wg_input("", Some(b.to_str().unwrap())))
            .unwrap()
            .unwrap();
        assert!(moved.wireguard_enrolled);
        let gw = stored_gateway(&store, id);
        assert!(gw.wireguard_hosts.is_empty());
        assert_eq!(gw.wireguard_enrolled_key.as_deref(), Some(WG_PEER_KEY));
        // Clearing the file drops both and keeps the key.
        enrolled(&a);
        let cleared = reg.update(id, wg_input("", None)).unwrap().unwrap();
        assert!(!cleared.wireguard_enrolled);
        assert_eq!(cleared.wireguard_public_key.as_deref(), Some(WG_PEER_KEY));
        let gw = stored_gateway(&store, id);
        assert_eq!(gw.wireguard, None);
        assert!(gw.wireguard_hosts.is_empty());
        assert_eq!(gw.wireguard_enrolled_key, None);
        assert_eq!(gw.wireguard_public_key.as_deref(), Some(WG_PEER_KEY));
    }
    #[tokio::test]
    async fn generating_requires_mobile_capability_and_platform_routing() {
        let home = tempfile::tempdir().unwrap();
        let id = "gw-capability";
        let mut old = wireguard_entry();
        old.as_object_mut().unwrap().remove("mobile_enrollment");
        let (origin, server) = discovery_stub(Some(old)).await;
        let store = store_with_gateway(home.path(), id, &origin);
        let manager = crate::gateway::GatewayManager::default();
        assert!(matches!(
            generate_wireguard_key(&store, &manager, id).await.unwrap(),
            WireguardKeyOutcome::NotOffered
        ));
        assert!(!store.lock().unwrap().wireguard_dir().exists());
        server.abort();
        let (origin, server) = discovery_stub(Some(wireguard_entry())).await;
        let home = tempfile::tempdir().unwrap();
        let store = store_with_gateway(home.path(), id, &origin);
        assert!(generate_wireguard_key(&store, &manager, id)
            .await
            .unwrap_err()
            .contains("transport is unavailable"));
        let fabric = crate::wireguard::Fabric::bind().await.unwrap();
        fabric.set_capability(Err("WireGuard requires iOS 17".into()));
        assert!(manager.fabric.set(fabric).is_ok());
        assert!(generate_wireguard_key(&store, &manager, id)
            .await
            .unwrap_err()
            .contains("iOS 17"));
        assert!(!store.lock().unwrap().wireguard_dir().exists());
        server.abort();
    }

    #[tokio::test]
    async fn generate_save_failures_preserve_the_previous_enrolled_key() {
        let (origin, server) = discovery_stub(Some(wireguard_entry())).await;
        for after in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let id = "gw-save";
            let store = store_with_gateway(home.path(), id, &origin);
            let manager = crate::gateway::GatewayManager::default();
            let fabric = crate::wireguard::Fabric::bind().await.unwrap();
            fabric.set_capability(Ok(()));
            assert!(manager.fabric.set(fabric).is_ok());
            generate_wireguard_key(&store, &manager, id).await.unwrap();
            let original = stored_gateway(&store, id);
            let path = original.wireguard_key_file.clone().unwrap();
            let bytes = fs::read(&path).unwrap();
            {
                let mut guard = store.lock().unwrap();
                let mut cfg = guard.get().unwrap();
                cfg.gateways[0].wireguard_enrollment = Some(WireguardEnrollment {
                    key_file: path.clone(),
                    addresses: vec!["10.7.0.2/32".into()],
                    allowed_ips: vec!["10.7.0.1/32".into()],
                    persistent_keepalive: None,
                    ingresses: vec![WireguardIngress {
                        id: "p1".into(),
                        endpoint: "wg.chan.app:51820".into(),
                        public_key: WG_PEER_KEY.into(),
                        hosts: Vec::new(),
                    }],
                });
                cfg.gateways[0].wireguard_enrolled_key = original.wireguard_public_key.clone();
                guard.save(&cfg).unwrap();
                guard.fail_save_for_test(after, 0);
            }
            assert!(generate_wireguard_key(&store, &manager, id)
                .await
                .unwrap_err()
                .contains("injected"));
            let actual = stored_gateway(&store, id);
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(actual.wireguard_enrollment.as_ref().unwrap().key_file, path);
            assert_eq!(actual.wireguard_enrolled_key, original.wireguard_public_key);
            assert_eq!(
                actual.wireguard_key_file == original.wireguard_key_file,
                !after
            );
            let count = fs::read_dir(store.lock().unwrap().wireguard_dir())
                .unwrap()
                .count();
            assert_eq!(count, if after { 2 } else { 1 });
            assert!(actual.wireguard_key_file.unwrap().exists());
        }
        server.abort();
    }
    #[tokio::test]
    async fn an_unknown_generate_save_outcome_keeps_both_keys_and_denies_transport() {
        let (origin, server) = discovery_stub(Some(wireguard_entry())).await;
        let home = tempfile::tempdir().unwrap();
        let id = "gw-unknown";
        let store = store_with_gateway(home.path(), id, &origin);
        let manager = crate::gateway::GatewayManager::default();
        let fabric = crate::wireguard::Fabric::bind().await.unwrap();
        fabric.set_capability(Ok(()));
        assert!(manager.fabric.set(Arc::clone(&fabric)).is_ok());
        generate_wireguard_key(&store, &manager, id).await.unwrap();
        let prior = stored_gateway(&store, id);
        let previous_path = prior.wireguard_key_file.clone().unwrap();
        let previous_bytes = fs::read(&previous_path).unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = &mut cfg.gateways[0];
            row.wireguard_enrolled_key = prior.wireguard_public_key.clone();
            row.wireguard_enrollment = Some(WireguardEnrollment {
                key_file: previous_path.clone(),
                addresses: vec!["10.7.0.2/32".into()],
                allowed_ips: vec!["10.7.0.1/32".into()],
                persistent_keepalive: None,
                ingresses: vec![WireguardIngress {
                    id: "p1".into(),
                    endpoint: "127.0.0.1:9".into(),
                    public_key: WG_PEER_KEY.into(),
                    hosts: vec![WireguardHost {
                        name: "*.private.example.test".into(),
                        addresses: vec!["10.7.0.1".parse().unwrap()],
                    }],
                }],
            });
            fabric
                .reconcile(row, crate::wireguard::prepare(row))
                .unwrap();
            guard.save(&cfg).unwrap();
            guard.fail_save_and_readback_for_test();
        }
        fabric.settled_gateway(id).await.unwrap();
        assert!(fabric
            .require_destination(id, "https://tenant.private.example.test")
            .is_ok());
        assert!(generate_wireguard_key(&store, &manager, id)
            .await
            .unwrap_err()
            .contains("injected"));
        assert!(store.lock().unwrap().get().is_err());
        assert!(fabric
            .require_destination(id, "https://tenant.private.example.test")
            .is_err());
        let disk = ConfigStore::at_path(home.path().join("desktop/config.json"))
            .get()
            .unwrap();
        let row = &disk.gateways[0];
        assert_eq!(fs::read(&previous_path).unwrap(), previous_bytes);
        assert_ne!(row.wireguard_key_file, prior.wireguard_key_file);
        assert!(row.wireguard_key_file.as_ref().unwrap().exists());
        assert_eq!(
            fs::read_dir(store.lock().unwrap().wireguard_dir())
                .unwrap()
                .count(),
            2
        );
        server.abort();
    }

    fn answered_snapshot() -> Arc<Mutex<crate::state::DevserverWindowSnapshot>> {
        use chan_server::connection_reading::{Clock, Stamp, SystemClock};
        let mut snapshot = crate::state::DevserverWindowSnapshot::default();
        let now = SystemClock.now();
        snapshot.health.opened(now);
        snapshot.health.ping_sent(now);
        snapshot.health.set_arrived(now);
        snapshot.health.pong(Stamp {
            mono: now.mono + std::time::Duration::from_millis(30),
            wall_ms: now.wall_ms + 30,
        });
        Arc::new(Mutex::new(snapshot))
    }

    #[test]
    fn both_row_builders_carry_the_reading_of_a_held_connection() {
        let (_dir, reg) = registry_with_gateway_roster();
        let rows = reg.list();
        let (plain, rostered) = (rows[0].id.clone(), rows[1].id.clone());
        assert!(rows.iter().all(|row| row.connection_health.is_none()));
        for id in [&plain, &rostered] {
            reg.feed.register_windows(id.clone(), answered_snapshot());
        }
        assert!(
            reg.list().iter().all(|row| row.connection_health.is_none()),
            "a reading showed for a connection the app does not hold"
        );
        for id in [&plain, &rostered] {
            reg.conns.set(
                id.clone(),
                crate::devserver::DevserverConn {
                    https: false,
                    host: "127.0.0.1".into(),
                    port: 8787,
                    token: "tok".into(),
                    name: "box".into(),
                    gateway: None,
                },
            );
        }
        let rows = reg.list();
        for row in &rows[..2] {
            let health = row
                .connection_health
                .as_ref()
                .unwrap_or_else(|| panic!("row {} carries no reading", row.id));
            assert_eq!(
                health.face,
                chan_server::ConnectionFace::Healthy,
                "{}",
                row.id
            );
            assert_eq!(health.rtt_ms, Some(30), "{}", row.id);
        }
        assert_eq!(
            rows[2].connection_health, None,
            "a rostered row with no connection carries a reading"
        );
        reg.conns.remove(&plain);
        assert_eq!(reg.list()[0].connection_health, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_update_and_key_gen_release_locks_before_transport_reconciled() {
        let id = "gw-1a2b3c4d";

        // Part 1: GatewayConfigRegistry::update releases store before transport_reconciled.
        {
            let home = tempfile::tempdir().unwrap();
            let store = store_with_gateway(home.path(), id, "https://id.example");
            let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
            let fabric = crate::wireguard::Fabric::bind().await.unwrap();
            fabric.set_capability(Ok(()));
            assert!(state.gateway_manager.fabric.set(fabric).is_ok());

            let (entered_tx, entered_rx) = std::sync::mpsc::channel::<(bool, bool)>();
            let hook_state = Arc::clone(&state);
            assert!(state
                .gateway_manager
                .transport_reconciled
                .set(Arc::new(move |_| {
                    let store_free = hook_state.store.try_lock().is_ok();
                    let gw_free = hook_state.gateway_manager.try_lock_state_for_test();
                    let _ = entered_tx.send((store_free, gw_free));
                    let _events = hook_state.recovery_event_lock.lock().unwrap();
                }))
                .is_ok());

            let registry = GatewayConfigRegistry::new(
                Arc::clone(&state.store),
                Arc::clone(&state.gateway_remove_hook),
                Arc::clone(&state.gateway_manager),
            );
            let events_guard = state.recovery_event_lock.lock().unwrap();
            let worker = std::thread::spawn(move || {
                registry.update(
                    id,
                    GatewayInput {
                        url: String::new(),
                        label: Some("renamed".into()),
                        wireguard: None,
                    },
                )
            });

            let (store_free, gw_free) = entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("update must reach transport_reconciled while recovery_event_lock is held");
            assert!(
                store_free,
                "store must be released before transport_reconciled in update"
            );
            assert!(
                gw_free,
                "gateway_manager.state must be released before transport_reconciled in update"
            );
            assert!(state.store.try_lock().is_ok());
            assert!(state.gateway_manager.try_lock_state_for_test());

            drop(events_guard);
            let updated = worker.join().expect("update worker did not panic").unwrap();
            assert_eq!(updated.expect("gateway exists").label, "renamed");
        }

        // Part 2: generate_wireguard_key releases store before transport_reconciled.
        {
            let (origin, server) = discovery_stub(Some(wireguard_entry())).await;
            let home = tempfile::tempdir().unwrap();
            let store = store_with_gateway(home.path(), id, &origin);
            let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
            let fabric = crate::wireguard::Fabric::bind().await.unwrap();
            fabric.set_capability(Ok(()));
            assert!(state.gateway_manager.fabric.set(fabric).is_ok());

            let (entered_tx, entered_rx) = std::sync::mpsc::channel::<(bool, bool)>();
            let hook_state = Arc::clone(&state);
            assert!(state
                .gateway_manager
                .transport_reconciled
                .set(Arc::new(move |_| {
                    let store_free = hook_state.store.try_lock().is_ok();
                    let gw_free = hook_state.gateway_manager.try_lock_state_for_test();
                    let _ = entered_tx.send((store_free, gw_free));
                    let _events = hook_state.recovery_event_lock.lock().unwrap();
                }))
                .is_ok());

            let events_guard = state.recovery_event_lock.lock().unwrap();
            let worker_state = Arc::clone(&state);
            let worker = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(generate_wireguard_key(
                    &worker_state.store,
                    &worker_state.gateway_manager,
                    id,
                ))
            });

            let (store_free, gw_free) = entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("generate_wireguard_key must reach transport_reconciled while recovery_event_lock is held");
            assert!(
                store_free,
                "store must be released before transport_reconciled in generate_wireguard_key"
            );
            assert!(
                gw_free,
                "gateway_manager.state must be released before transport_reconciled in generate_wireguard_key"
            );
            assert!(state.store.try_lock().is_ok());
            assert!(state.gateway_manager.try_lock_state_for_test());

            drop(events_guard);
            let outcome = worker
                .join()
                .expect("generate_wireguard_key worker did not panic")
                .unwrap();
            assert!(matches!(outcome, WireguardKeyOutcome::Generated(_)));
            server.abort();
        }
    }
}
