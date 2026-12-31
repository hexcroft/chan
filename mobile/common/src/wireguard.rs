//! The mobile process's stable CONNECT proxy and retained WireGuard policy.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use base64::Engine;
use chan_wireguard::{
    ConnectProxy, HostRoute, ProtectedDestinations, ProxyClient, ProxyRoute, Tunnel,
};
use futures::future::{BoxFuture, FutureExt, Shared};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_util::sync::CancellationToken;

use crate::config::{Gateway, WireguardProtection};

const RETIRE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_HEAD: usize = 16 * 1024;
/// The launcher's words for a tunnel whose driver has stopped.
const STOPPED: &str = "stopped; connect the gateway again";
/// Generic refusal for destinations routed through another gateway so remote
/// pages do not observe sibling gateway identifiers.
const CONFLICTING_OWNER: &str = "WireGuard: destination is routed by another gateway";
static NATIVE_PROXY: OnceLock<ProxyClient> = OnceLock::new();

pub(crate) struct WsRoute {
    proxy: ProxyClient,
    host: String,
    port: u16,
}

fn is_direct_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "[::1]") || host.eq_ignore_ascii_case("localhost")
}

/// Resolve the WireGuard CONNECT route for a WebSocket upgrade URI, mirroring
/// [`client_builder`]. Only exact loopback hosts are exempt from proxying.
pub(crate) fn ws_route(
    uri: &Uri,
    override_proxy: Option<&ProxyClient>,
) -> Result<Option<WsRoute>, String> {
    let Some(raw_host) = uri.host() else {
        return Ok(None);
    };
    let host = raw_host.trim_matches(|c| c == '[' || c == ']').to_string();
    if is_direct_host(&host) {
        return Ok(None);
    }
    let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
        Some("wss") | Some("https") => 443,
        _ => 80,
    });
    match override_proxy.or_else(|| NATIVE_PROXY.get()) {
        Some(proxy) => Ok(Some(WsRoute {
            proxy: proxy.clone(),
            host,
            port,
        })),
        None => {
            #[cfg(any(not(test), target_os = "ios", target_os = "android"))]
            return Err("WireGuard: native proxy has not been initialized".into());
            #[cfg(all(test, not(target_os = "ios"), not(target_os = "android")))]
            Ok(None)
        }
    }
}

pub(crate) async fn connect_through(route: WsRoute) -> std::io::Result<TcpStream> {
    tokio::time::timeout(CONNECT_TIMEOUT, connect_through_unbounded(route))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "CONNECT through the WireGuard proxy timed out",
            )
        })?
}

async fn connect_through_unbounded(route: WsRoute) -> std::io::Result<TcpStream> {
    let WsRoute { proxy, host, port } = route;
    let mut stream = TcpStream::connect(proxy.address()).await?;
    stream.set_nodelay(true)?;
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Authorization: {}\r\n\r\n",
        proxy.authorization(),
    );
    stream.write_all(request.as_bytes()).await?;
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        if stream.read(&mut byte).await? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the WireGuard proxy closed during CONNECT",
            ));
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() >= MAX_RESPONSE_HEAD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the WireGuard proxy's CONNECT response head never ended",
            ));
        }
    }
    let status = connect_status(&head).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the WireGuard proxy answered CONNECT with no HTTP status line",
        )
    })?;
    if status != 200 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("the WireGuard proxy answered {status} to CONNECT"),
        ));
    }
    Ok(stream)
}

fn connect_status(head: &[u8]) -> Option<u16> {
    let line_end = head.windows(2).position(|pair| pair == b"\r\n")?;
    let line = std::str::from_utf8(&head[..line_end]).ok()?;
    let mut parts = line.splitn(3, ' ');
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse().ok()
}

pub(crate) fn client_builder_with_proxy(
    builder: reqwest::ClientBuilder,
    proxy: &ProxyClient,
) -> Result<reqwest::ClientBuilder, String> {
    let endpoint = url::Url::parse(&format!("http://{}", proxy.address()))
        .map_err(|error| format!("WireGuard: invalid proxy address: {error}"))?;
    // Only the selected hop may have proxy credentials. Redirects must
    // rebuild the request so a change of scheme also reselects that hop.
    let rule = reqwest::Proxy::custom(move |url| {
        (!url.host_str().is_some_and(is_direct_host)).then(|| endpoint.clone())
    })
    .basic_auth(proxy.username(), proxy.password());
    Ok(builder
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .proxy(rule))
}

pub(crate) fn client_builder(
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::ClientBuilder, String> {
    match NATIVE_PROXY.get() {
        Some(proxy) => client_builder_with_proxy(builder, proxy),
        None => {
            #[cfg(any(not(test), target_os = "ios", target_os = "android"))]
            return Err("WireGuard: native proxy has not been initialized".into());
            #[cfg(all(test, not(target_os = "ios"), not(target_os = "android")))]
            Ok(builder
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none()))
        }
    }
}

pub(crate) fn configured(gateway: &Gateway) -> bool {
    gateway.wireguard.is_some()
        || gateway.wireguard_enrollment.is_some()
        || gateway.wireguard_public_key.is_some()
}

pub(crate) struct Prepared {
    pub(crate) protection: WireguardProtection,
    configs: Result<Vec<IngressConfig>, String>,
    configured: bool,
    manual_no_hosts: bool,
}

impl Prepared {
    pub(crate) fn validate(&self) -> Result<(), String> {
        validate_protection(&self.protection)?;
        if let Ok(configs) = &self.configs {
            let mut ids = std::collections::HashSet::new();
            for config in configs {
                if !ids.insert(&config.id) {
                    return Err("WireGuard: duplicate ingress id".into());
                }
                for host in &config.hosts {
                    if host.addresses.iter().any(|address| {
                        !config
                            .config
                            .peer
                            .allowed_ips
                            .iter()
                            .any(|network| network.contains(*address))
                    }) {
                        return Err("WireGuard: a host address is outside AllowedIPs".into());
                    }
                }
            }
        }
        Ok(())
    }
}

fn validate_protection(protection: &WireguardProtection) -> Result<(), String> {
    let networks = crate::wireguard_keys::cidrs(&protection.networks)
        .ok_or("WireGuard: invalid protected networks")?;
    ProtectedDestinations {
        hosts: protection.hosts.clone(),
        networks,
    }
    .validate()
    .map_err(|error| format!("WireGuard: {error}"))
}

struct IngressConfig {
    id: String,
    fingerprint: [u8; 32],
    config: chan_wireguard::config::Config,
    hosts: Vec<HostRoute>,
    manual_file: Option<std::path::PathBuf>,
}

impl IngressConfig {
    fn new(
        id: String,
        config: chan_wireguard::config::Config,
        hosts: Vec<HostRoute>,
        manual_file: Option<std::path::PathBuf>,
    ) -> Self {
        let mut digest = Sha256::new();
        digest.update(format!("{config:?}{hosts:?}"));
        digest.update(config.private_key.to_bytes());
        if let Some(key) = config.peer.preshared_key {
            digest.update(key);
        }
        Self {
            id,
            fingerprint: digest.finalize().into(),
            config,
            hosts,
            manual_file,
        }
    }
}

/// Learn policy even when the private key cannot be loaded. Never derive a
/// wildcard from discovery's gateway-wide namespace: other nodes stay public.
pub(crate) fn prepare(gateway: &Gateway) -> Prepared {
    let manual_no_hosts = gateway.wireguard.is_some() && gateway.wireguard_hosts.is_empty();
    let mut protection = gateway.wireguard_protection.clone();
    let configs = (|| {
        if gateway.wireguard.is_some() && gateway.wireguard_enrollment.is_some() {
            return Err(
                "WireGuard: both a manual file and enrolled parameters are configured".into(),
            );
        }
        if let Some(enrollment) = &gateway.wireguard_enrollment {
            let allowed = crate::wireguard_keys::cidrs(&enrollment.allowed_ips)
                .filter(|nets| !nets.is_empty())
                .ok_or("WireGuard: invalid enrolled AllowedIPs")?;
            crate::wireguard_keys::validate_ingresses(&enrollment.ingresses, &allowed)
                .map_err(|()| "WireGuard: invalid enrolled ingresses")?;
            protection.retain(&WireguardProtection {
                hosts: enrollment
                    .ingresses
                    .iter()
                    .flat_map(|ingress| ingress.hosts.iter().map(|host| host.name.clone()))
                    .collect(),
                networks: allowed.iter().map(ToString::to_string).collect(),
            });
            if gateway.wireguard_pending_enrollment.is_some() {
                return Err(crate::wireguard_keys::FRESH_KEY_REQUIRED.into());
            }
            let key = gateway
                .wireguard_enrolled_key
                .as_deref()
                .ok_or("WireGuard: enrollment has no enrolled key")?;
            if gateway.wireguard_public_key.as_deref() != Some(key) {
                return Err(
                    "WireGuard: the selected key is not enrolled; connect again to enroll it"
                        .into(),
                );
            }
            enrollment
                .configs(key)?
                .into_iter()
                .zip(&enrollment.ingresses)
                .map(|(config, ingress)| {
                    Ok(IngressConfig::new(
                        format!("{}/{}", gateway.id, ingress.id),
                        config,
                        host_routes(&ingress.hosts),
                        None,
                    ))
                })
                .collect()
        } else if let Some(path) = &gateway.wireguard {
            let config =
                chan_wireguard::config::read_file(path).map_err(|e| format!("WireGuard: {e}"))?;
            protection.retain(&WireguardProtection {
                hosts: gateway
                    .wireguard_hosts
                    .iter()
                    .map(|host| host.name.clone())
                    .collect(),
                networks: config
                    .peer
                    .allowed_ips
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            });
            Ok(vec![IngressConfig::new(
                gateway.id.clone(),
                config,
                host_routes(&gateway.wireguard_hosts),
                Some(path.clone()),
            )])
        } else if gateway.wireguard_public_key.is_some() {
            Err("WireGuard: the selected key has not been enrolled".into())
        } else {
            Ok(Vec::new())
        }
    })();
    protection.hosts = protection
        .hosts
        .into_iter()
        .map(|host| host.to_ascii_lowercase())
        .collect();
    protection.retain(&WireguardProtection::default());
    Prepared {
        protection,
        configs,
        configured: configured(gateway),
        manual_no_hosts,
    }
}

/// Reconcile only public enrolled parameters. Manual files retain their policy.
pub(crate) fn reconcile_discovery(
    gateway: &mut Gateway,
    discovery: &crate::devserver::GatewayDiscovery,
) -> Result<bool, String> {
    if !gateway.enabled || gateway.wireguard.is_some() {
        return Ok(false);
    }
    let (Some(enrollment), Some(entry)) = (&gateway.wireguard_enrollment, &discovery.wireguard)
    else {
        return Ok(false);
    };
    let Some(ingresses) = &entry.ingresses else {
        return Ok(false);
    };
    entry.validate()?;
    let mut next = enrollment.clone();
    next.ingresses = ingresses.clone();
    next.allowed_ips = entry
        .allowed_ips
        .clone()
        .ok_or("WireGuard: discovery has no AllowedIPs")?;
    next.persistent_keepalive = entry.persistent_keepalive;
    if &next == enrollment {
        return Ok(false);
    }
    gateway.wireguard_enrollment = Some(next);
    Ok(true)
}

fn host_routes(hosts: &[crate::config::WireguardHost]) -> Vec<HostRoute> {
    hosts
        .iter()
        .map(|host| HostRoute {
            name: host.name.clone(),
            addresses: host.addresses.clone(),
        })
        .collect()
}

fn next_ingress_instance() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

static NEXT_REFRESH_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CLAIM_ID: AtomicU64 = AtomicU64::new(1);

fn next_refresh_id() -> u64 {
    NEXT_REFRESH_ID.fetch_add(1, Ordering::Relaxed)
}

fn next_claim_id() -> u64 {
    NEXT_CLAIM_ID.fetch_add(1, Ordering::Relaxed)
}

/// Identifies a caller or recovery worker that owns retry claims on an
/// in-flight tunnel refresh so overlapping waits release only their own claims.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct RefreshOwner(u64);

impl RefreshOwner {
    #[cfg(test)]
    pub(crate) const GATEWAY_DIRECT: Self = Self(0);
    #[cfg(test)]
    pub(crate) const INGRESS_DIRECT: Self = Self(u64::MAX);

    pub(crate) fn for_job(job_id: u64) -> Self {
        Self(job_id)
    }

    #[cfg(test)]
    pub(crate) fn test_owner(id: u64) -> Self {
        Self(id)
    }
}

type RefreshResult = Shared<BoxFuture<'static, Result<(), String>>>;

/// Why a gateway's tunnel refresh did not end ready.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RefreshError {
    /// The wait ended with no ingress answered; the refreshes keep running.
    TimedOut,
    Failed(String),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => f.write_str("WireGuard: authenticated tunnel refresh timed out"),
            Self::Failed(error) => f.write_str(error),
        }
    }
}

impl From<RefreshError> for String {
    fn from(error: RefreshError) -> Self {
        error.to_string()
    }
}

/// A tunnel refresh of this foreground period, shared by every recovery
/// that waits on it. Active callers hold per-attempt claim ids and timed-out
/// retries hold owner claims so overlapping completions never discard another
/// caller's answer, while unclaimed late answers are never reused.
#[derive(Clone)]
struct InflightRefresh {
    refresh_id: u64,
    result: RefreshResult,
    task: tokio::task::AbortHandle,
    partial_deadline: tokio::time::Instant,
    active_claims: BTreeMap<u64, RefreshOwner>,
    retry_claims: BTreeSet<RefreshOwner>,
}

impl InflightRefresh {
    /// The refresh's answer once it has ended, whether or not a waiter has
    /// seen it yet.
    fn answer(&self) -> Option<Result<(), String>> {
        self.result.clone().now_or_never()
    }

    fn has_any_claim(&self) -> bool {
        !self.active_claims.is_empty() || !self.retry_claims.is_empty()
    }

    fn is_claimed_by(&self, owner: RefreshOwner) -> bool {
        self.retry_claims.contains(&owner)
            || self.active_claims.values().any(|active| *active == owner)
    }
}

#[derive(Clone)]
struct Ingress {
    id: String,
    fingerprint: [u8; 32],
    route: ProxyRoute,
    refresh: Option<InflightRefresh>,
    instance: u64,
    #[cfg(test)]
    test_closed: bool,
}

impl Ingress {
    fn is_closed(&self) -> bool {
        #[cfg(test)]
        if self.test_closed {
            return true;
        }
        self.route.tunnel.is_closed()
    }
}

#[derive(Clone)]
struct IngressRefusal {
    id: String,
    reason: String,
    hosts: Vec<HostRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DesiredRoute {
    id: String,
    fingerprint: [u8; 32],
}

#[derive(Clone, Default)]
struct Row {
    routes: Vec<Ingress>,
    desired: Vec<DesiredRoute>,
    protection: WireguardProtection,
    enabled: bool,
    gateway_refusal: Option<String>,
    configured: bool,
    manual_no_hosts: bool,
    suspended: bool,
    order: u64,
    ingress_refusals: Vec<IngressRefusal>,
}

#[derive(Clone, Default)]
struct Policy {
    rows: BTreeMap<String, Row>,
    retained: WireguardProtection,
    retiring: Vec<(String, CancellationToken)>,
    next_order: u64,
}

#[cfg(test)]
pub(crate) struct ScriptedRefreshStep {
    pub(crate) started: Option<Arc<tokio::sync::Notify>>,
    pub(crate) gate: Option<Arc<tokio::sync::Semaphore>>,
    pub(crate) result: Result<(), String>,
}

pub(crate) struct Fabric {
    proxy: Arc<ConnectProxy>,
    proxy_client: ProxyClient,
    pub(crate) cache_ready: AtomicBool,
    pub(crate) cache_attempted: AtomicBool,
    runtime: tokio::runtime::Handle,
    capability: OnceLock<Result<(), String>>,
    policy: Mutex<Policy>,
    lifecycle: AtomicU64,
    #[cfg(test)]
    pub(crate) refresh_attempts: AtomicU64,
    #[cfg(test)]
    pub(crate) fail_refresh: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) probe_unavailable: std::sync::atomic::AtomicBool,
    /// Tunnel refreshes started, each one call to a tunnel.
    #[cfg(test)]
    pub(crate) refresh_calls: AtomicU64,
    /// Run the tunnel's own refresh instead of the stand-in.
    #[cfg(test)]
    pub(crate) real_refresh: std::sync::atomic::AtomicBool,
    /// The stand-in refresh answers once this gate opens or closes.
    #[cfg(test)]
    pub(crate) refresh_gate: Mutex<Arc<tokio::sync::Semaphore>>,
    /// The stand-in refresh answers `Err` instead of `Ok`.
    #[cfg(test)]
    pub(crate) refresh_fails: std::sync::atomic::AtomicBool,
    /// Per-ingress scripted stand-in steps consulted ahead of `refresh_gate`.
    #[cfg(test)]
    pub(crate) refresh_scripts:
        Mutex<HashMap<String, std::collections::VecDeque<ScriptedRefreshStep>>>,
    /// Tunnel refreshes started, keyed by full ingress id.
    #[cfg(test)]
    pub(crate) per_ingress_calls: Mutex<HashMap<String, u64>>,
    /// Injected `Tunnel::start` failures keyed by full ingress id.
    #[cfg(test)]
    pub(crate) start_failures: Mutex<HashMap<String, String>>,
    /// One-shot barrier paused after a wait succeeds and before policy release.
    #[cfg(test)]
    pub(crate) post_answer_barrier:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Semaphore>)>>,
    /// A gateway recovery's first backoff, in place of the production one.
    #[cfg(test)]
    pub(crate) first_recovery_backoff: Mutex<Option<Duration>>,
    #[cfg(test)]
    pub(crate) on_suspend: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    proxy_probe_answers: Mutex<std::collections::VecDeque<Result<bool, std::io::ErrorKind>>>,
}

impl Fabric {
    async fn bind_open() -> Result<Arc<Self>, String> {
        let (proxy, proxy_client) = ConnectProxy::bind_authenticated(
            Vec::new(),
            "127.0.0.1:0".parse().expect("loopback socket"),
        )
        .await
        .map_err(|error| format!("WireGuard: binding local proxy: {error}"))?;
        Ok(Arc::new(Self {
            proxy: Arc::new(proxy),
            proxy_client,
            cache_ready: AtomicBool::new(true),
            cache_attempted: AtomicBool::new(false),
            runtime: tokio::runtime::Handle::current(),
            capability: OnceLock::new(),
            policy: Mutex::new(Policy::default()),
            lifecycle: AtomicU64::new(0),
            #[cfg(test)]
            refresh_attempts: AtomicU64::new(0),
            #[cfg(test)]
            fail_refresh: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            probe_unavailable: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            refresh_calls: AtomicU64::new(0),
            #[cfg(test)]
            real_refresh: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            refresh_gate: Mutex::new({
                let open = tokio::sync::Semaphore::new(0);
                open.close();
                Arc::new(open)
            }),
            #[cfg(test)]
            refresh_fails: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            refresh_scripts: Mutex::new(HashMap::new()),
            #[cfg(test)]
            per_ingress_calls: Mutex::new(HashMap::new()),
            #[cfg(test)]
            start_failures: Mutex::new(HashMap::new()),
            #[cfg(test)]
            post_answer_barrier: Mutex::new(None),
            #[cfg(test)]
            first_recovery_backoff: Mutex::new(None),
            #[cfg(test)]
            on_suspend: Mutex::new(None),
            #[cfg(test)]
            proxy_probe_answers: Mutex::new(std::collections::VecDeque::new()),
        }))
    }

    #[cfg(test)]
    pub(crate) async fn bind() -> Result<Arc<Self>, String> {
        Self::bind_open().await
    }

    /// Keep loopback proxy requests closed until the phone proves its listener.
    pub(crate) async fn bind_for_mobile() -> Result<Arc<Self>, String> {
        let fabric = Self::bind_open().await?;
        fabric.set_proxy_loopback_allowed(false);
        #[cfg(target_os = "android")]
        fabric.cache_ready.store(false, Ordering::Release);
        Ok(fabric)
    }

    pub(crate) fn proxy_client(&self) -> &ProxyClient {
        &self.proxy_client
    }

    pub(crate) fn address(&self) -> SocketAddr {
        self.proxy.local_addr()
    }

    /// Monotonic generation bumped after each completed proxy listener restart.
    pub(crate) fn proxy_listener_generation(&self) -> u64 {
        self.proxy.listener_generation()
    }

    /// Active tunnel ingress instance serving `(gateway_id, origin)`, covering
    /// both explicit host/IP routes and single-ingress manual-DNS gateways.
    pub(crate) fn target_ingress_instance(&self, gateway_id: &str, origin: &str) -> Option<u64> {
        let policy = self.policy.lock().unwrap_or_else(|err| err.into_inner());
        match resolve_target_ingress(&policy, gateway_id, origin, true) {
            TargetIngress::Ingress { instance, .. }
            | TargetIngress::ManualDns(ManualDnsTarget::Live { instance, .. }) => Some(instance),
            _ => None,
        }
    }

    pub(crate) fn can_probe_proxy_listener(&self) -> bool {
        #[cfg(test)]
        return !self.probe_unavailable.load(Ordering::Relaxed);
        #[cfg(not(test))]
        true
    }

    /// The proxy owner authenticates a fresh listener answer without a
    /// launcher credential or a forwarded CONNECT.
    pub(crate) async fn probe_proxy_listener(&self) -> std::io::Result<bool> {
        #[cfg(test)]
        let answer = { self.proxy_probe_answers.lock().unwrap().pop_front() };
        #[cfg(test)]
        if let Some(answer) = answer {
            return answer.map_err(std::io::Error::from);
        }
        tokio::time::timeout(Duration::from_millis(500), self.proxy.probe_listener())
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "proxy probe timed out")
            })?
    }

    #[cfg(test)]
    pub(crate) fn queue_proxy_probe_for_test(&self, answer: Result<bool, std::io::ErrorKind>) {
        self.proxy_probe_answers.lock().unwrap().push_back(answer);
    }

    pub(crate) fn set_proxy_loopback_allowed(&self, allowed: bool) {
        self.proxy.set_loopback_allowed(allowed);
    }

    /// Proxy listener seam. The transport supplies the same-port replacement;
    /// foreground recovery proves the listener before starting gateway work.
    pub(crate) async fn restart_proxy_listener(&self) -> Result<(), String> {
        tracing::info!(
            port = self.address().port(),
            "proxy listener restart requested"
        );
        let proxy = Arc::clone(&self.proxy);
        // Close/rebind must finish even if a foreground command is cancelled.
        let addr = tokio::spawn(async move { proxy.restart_listener().await })
            .await
            .map_err(|error| format!("WireGuard: proxy listener restart task failed: {error}"))?
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AddrInUse {
                    format!(
                        "WireGuard: local proxy port {} is taken: {error}",
                        self.address().port()
                    )
                } else {
                    format!("WireGuard: restarting local proxy listener: {error}")
                }
            })?;
        if addr != self.address() {
            return Err(format!(
                "WireGuard: proxy listener moved from {} to {addr}",
                self.address()
            ));
        }
        tracing::info!(port = addr.port(), "proxy listener restarted");
        Ok(())
    }

    pub(crate) fn install_native_proxy(&self) -> Result<(), String> {
        NATIVE_PROXY
            .set(self.proxy_client().clone())
            .map_err(|_| "WireGuard: native proxy already initialized".into())
    }

    pub(crate) fn set_capability(&self, capability: Result<(), String>) {
        let _ = self.capability.set(capability);
    }

    pub(crate) fn capability(&self) -> Result<(), String> {
        self.capability
            .get()
            .cloned()
            .unwrap_or_else(|| Err("WireGuard: WebView routing is not initialized".into()))
    }

    fn publish(&self, policy: &mut Policy, gateway: &str) -> Result<(), String> {
        let networks = crate::wireguard_keys::cidrs(&policy.retained.networks)
            .ok_or("WireGuard: invalid saved protected networks")?;
        let mut rows = policy.rows.values().collect::<Vec<_>>();
        rows.sort_by_key(|row| row.order);
        let routes = rows
            .into_iter()
            .flat_map(|row| {
                row.routes
                    .iter()
                    .map(|ingress| (ingress.id.clone(), ingress.route.clone()))
            })
            .collect();
        let retirement = self
            .proxy
            .replace_protected_routes(
                routes,
                ProtectedDestinations {
                    hosts: policy.retained.hosts.clone(),
                    networks,
                },
            )
            .map_err(|error| format!("WireGuard: publishing routes: {error}"))?;
        policy.retiring.retain(|(_, fence)| !fence.is_cancelled());
        let fence = CancellationToken::new();
        policy.retiring.push((gateway.to_string(), fence.clone()));
        // The task retains the original wait through any caller's timeout.
        self.runtime.spawn(async move {
            retirement.wait().await;
            fence.cancel();
        });
        Ok(())
    }

    pub(crate) fn protect(&self, protection: &WireguardProtection) -> Result<(), String> {
        validate_protection(protection)?;
        let mut current = self.policy.lock().unwrap();
        let mut policy = current.clone();
        policy.retained.retain(protection);
        self.publish(&mut policy, "")?;
        *current = policy;
        Ok(())
    }

    pub(crate) fn reconcile(&self, gateway: &Gateway, prepared: Prepared) -> Result<(), String> {
        prepared.validate()?;
        let mut current = self.policy.lock().unwrap();
        let mut policy = current.clone();
        policy.retained.retain(&prepared.protection);
        let globally_suspended = self.lifecycle.load(Ordering::Acquire) & 1 != 0;
        let previous = policy.rows.remove(&gateway.id).unwrap_or_else(|| {
            let order = policy.next_order;
            policy.next_order += 1;
            Row {
                order,
                suspended: globally_suspended,
                ..Row::default()
            }
        });
        let mut row = Row {
            protection: prepared.protection,
            enabled: gateway.enabled,
            configured: prepared.configured,
            manual_no_hosts: prepared.manual_no_hosts,
            order: previous.order,
            suspended: previous.suspended,
            ..Row::default()
        };
        if gateway.enabled {
            if let Ok(configs) = &prepared.configs {
                row.desired = configs
                    .iter()
                    .map(|config| DesiredRoute {
                        id: config.id.clone(),
                        fingerprint: config.fingerprint,
                    })
                    .collect();
            }
        }
        let admissible = if !gateway.enabled {
            Err("WireGuard: disconnected".into())
        } else {
            self.capability()
        };
        match prepared.configs.and_then(|configs| {
            if row.configured {
                admissible.map(|()| configs)
            } else {
                Ok(configs)
            }
        }) {
            Err(reason) => row.gateway_refusal = Some(reason),
            Ok(configs) => {
                let _runtime = self.runtime.enter();
                for next in configs {
                    if let Some(ingress) = previous.routes.iter().find(|old| {
                        old.id == next.id && old.fingerprint == next.fingerprint && !old.is_closed()
                    }) {
                        row.routes.push(ingress.clone());
                        continue;
                    }
                    if let Some(file) = &next.manual_file {
                        if next.config.peer.preshared_key.is_none() {
                            tracing::warn!(
                                gateway = %gateway.id,
                                file = %file.display(),
                                "manual WireGuard file has no PresharedKey; traffic lacks post-quantum protection"
                            );
                        }
                    }
                    #[cfg(test)]
                    let start_override = self.start_failures.lock().unwrap().get(&next.id).cloned();
                    #[cfg(not(test))]
                    let start_override: Option<String> = None;
                    let started = match start_override {
                        Some(error) => Err(error),
                        None => Tunnel::start(next.config).map_err(|error| error.to_string()),
                    };
                    match started {
                        Ok(tunnel) => row.routes.push(Ingress {
                            id: next.id,
                            fingerprint: next.fingerprint,
                            route: ProxyRoute {
                                tunnel,
                                hosts: next.hosts,
                            },
                            refresh: None,
                            instance: next_ingress_instance(),
                            #[cfg(test)]
                            test_closed: false,
                        }),
                        Err(error) => {
                            let reason = format!("WireGuard: {}: {error}", next.id);
                            row.ingress_refusals.push(IngressRefusal {
                                id: next.id,
                                reason,
                                hosts: next.hosts,
                            });
                        }
                    }
                }
            }
        }
        // Unpark once the fabric is back in the foreground and this gateway has
        // no whole-gateway refusal, so healthy siblings remain usable when one
        // ingress fails to start.
        if !globally_suspended && gateway.enabled && row.gateway_refusal.is_none() {
            row.suspended = false;
        }
        policy.rows.insert(gateway.id.clone(), row);
        self.publish(&mut policy, &gateway.id)?;
        *current = policy;
        Ok(())
    }

    /// Synchronously deny before asynchronous connection/session cleanup.
    pub(crate) fn deny(&self, id: &str) -> Result<(), String> {
        let mut current = self.policy.lock().unwrap();
        let mut policy = current.clone();
        let globally_suspended = self.lifecycle.load(Ordering::Acquire) & 1 != 0;
        if let Some(row) = policy.rows.get_mut(id) {
            row.routes.clear();
            row.desired.clear();
            row.ingress_refusals.clear();
            row.enabled = false;
            if !globally_suspended {
                row.suspended = false;
            }
            row.gateway_refusal = Some("WireGuard: disconnected".into());
        }
        self.publish(&mut policy, id)?;
        *current = policy;
        Ok(())
    }

    pub(crate) async fn settled(&self) -> Result<(), String> {
        let fences = self.policy.lock().unwrap().retiring.clone();
        tokio::time::timeout(RETIRE_TIMEOUT, async {
            for (_, fence) in fences {
                fence.cancelled().await;
            }
        })
        .await
        .map_err(|_| "WireGuard: previous connections are still closing; try again".into())
    }

    pub(crate) async fn settled_gateway(&self, id: &str) -> Result<(), String> {
        tokio::time::timeout(RETIRE_TIMEOUT, self.wait_retired(id))
            .await
            .map_err(|_| {
                "WireGuard: previous gateway connections are still closing; try again".into()
            })
    }

    pub(crate) async fn wait_retired(&self, id: &str) {
        let fences = self.policy.lock().unwrap().retiring.clone();
        for (gateway, fence) in fences {
            if gateway == id {
                fence.cancelled().await;
            }
        }
    }

    pub(crate) fn suspend(&self) {
        let mut policy = self.policy.lock().unwrap();
        for row in policy.rows.values_mut() {
            row.suspended = true;
            // A refresh left waiting would hold the tunnel's next one behind it.
            for ingress in &mut row.routes {
                if let Some(refresh) = ingress.refresh.take() {
                    refresh.task.abort();
                }
            }
        }
        self.lifecycle
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
                Some(epoch.wrapping_add(2) | 1)
            })
            .expect("infallible lifecycle update");
        drop(policy);
        #[cfg(test)]
        if let Some(hook) = self.on_suspend.lock().unwrap().as_ref() {
            hook();
        }
    }

    pub(crate) fn resume_ticket(&self) -> u64 {
        self.lifecycle.load(Ordering::Acquire)
    }

    pub(crate) fn resume(&self, ticket: u64) -> bool {
        self.lifecycle
            .compare_exchange(ticket, ticket & !1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// How a reconciled WireGuard gateway configuration differs from the desired
/// and active routes held by [`Fabric`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteChange {
    /// Desired routes match and every started tunnel is open, or the gateway
    /// holds no desired or active routes and the reconciled config produces
    /// none.
    None,
    /// Desired routes match, but at least one started tunnel stopped and will
    /// restart.
    RestartOnly,
    /// The gateway id is unknown, or its enabled state, retained protection,
    /// configured or manual-host policy, config validity with desired or active
    /// routes, desired route count, order, ingress ids, or fingerprints
    /// changed.
    PolicyChanged,
}

impl Fabric {
    pub(crate) fn route_change(&self, id: &str, prepared: &Prepared, enabled: bool) -> RouteChange {
        let policy = self.policy.lock().unwrap();
        let Some(row) = policy.rows.get(id) else {
            return RouteChange::PolicyChanged;
        };
        if row.protection != prepared.protection
            || row.manual_no_hosts != prepared.manual_no_hosts
            || row.configured != prepared.configured
        {
            return RouteChange::PolicyChanged;
        }
        match &prepared.configs {
            Ok(configs) if enabled => {
                if configs.len() != row.desired.len()
                    || configs
                        .iter()
                        .zip(&row.desired)
                        .any(|(next, old)| next.id != old.id || next.fingerprint != old.fingerprint)
                {
                    RouteChange::PolicyChanged
                } else if row.routes.iter().any(|old| old.is_closed()) {
                    RouteChange::RestartOnly
                } else {
                    RouteChange::None
                }
            }
            _ => {
                if row.desired.is_empty() && row.routes.is_empty() {
                    RouteChange::None
                } else {
                    RouteChange::PolicyChanged
                }
            }
        }
    }

    pub(crate) fn is_configured(&self, id: &str) -> bool {
        self.policy
            .lock()
            .unwrap()
            .rows
            .get(id)
            .is_some_and(|row| row.configured)
    }

    /// Refresh every ingress of a gateway in parallel without discarding
    /// live streams. Delegates to [`Self::refresh_gateway_for_origin`] for
    /// gateway-wide callers.
    #[cfg(test)]
    pub(crate) async fn refresh_gateway(
        &self,
        id: &str,
        wait: Duration,
    ) -> Result<(), RefreshError> {
        self.refresh_gateway_for_origin(id, None, wait, RefreshOwner::GATEWAY_DIRECT)
            .await
    }

    /// Refresh the tunnel route for `origin` (or every ingress of the gateway
    /// when `origin` is `None`) without discarding live streams. Non-target
    /// live routes are warmed in the background without blocking readiness for
    /// the requested page.
    pub(crate) async fn refresh_gateway_for_origin(
        &self,
        id: &str,
        origin: Option<&str>,
        wait: Duration,
        owner: RefreshOwner,
    ) -> Result<(), RefreshError> {
        let failed = |error: &str| RefreshError::Failed(error.into());
        let claim_id = next_claim_id();

        let plan = {
            let mut policy = self.policy.lock().unwrap();
            // `suspend` moves the lifecycle under this lock.
            let start_lifecycle = self.lifecycle.load(Ordering::Acquire);
            if start_lifecycle & 1 != 0 {
                return Err(failed(
                    "WireGuard: no tunnel refresh while the app is in the background",
                ));
            }
            let Some(row) = policy.rows.get(id) else {
                return Err(failed("WireGuard: gateway route is missing"));
            };
            if !row.enabled {
                return Err(failed(
                    row.gateway_refusal
                        .as_deref()
                        .unwrap_or("WireGuard: disconnected"),
                ));
            }
            if !row.configured {
                return Ok(());
            }

            if let Some(target_origin) = origin {
                let target = resolve_target_ingress(&policy, id, target_origin, true);
                let target_idx = match &target {
                    TargetIngress::Ingress { idx, .. }
                    | TargetIngress::ManualDns(ManualDnsTarget::Live { idx, .. }) => Some(*idx),
                    _ => None,
                };
                let Some(row) = policy.rows.get_mut(id) else {
                    return Err(failed("WireGuard: gateway route is missing"));
                };
                // Warm live sibling routes before any early return so a wake
                // on a public page or unavailable target still refreshes live
                // gateway tunnels without blocking the page's own outcome.
                if !row.suspended && row.gateway_refusal.is_none() {
                    for (idx, ingress) in row.routes.iter_mut().enumerate() {
                        if Some(idx) != target_idx && !ingress.is_closed() {
                            self.warm_refresh(ingress, wait);
                        }
                    }
                }
                let idx = match target {
                    TargetIngress::NoRow => {
                        return Err(failed("WireGuard: gateway route is missing"));
                    }
                    TargetIngress::Unprotected => return Ok(()),
                    TargetIngress::Invalid(reason) => return Err(RefreshError::Failed(reason)),
                    TargetIngress::ConflictingOwner => return Err(failed(CONFLICTING_OWNER)),
                    TargetIngress::Closed | TargetIngress::ManualDns(ManualDnsTarget::Closed) => {
                        return Err(RefreshError::Failed(format!("WireGuard: {STOPPED}")));
                    }
                    TargetIngress::Missing(reason)
                    | TargetIngress::ManualDns(ManualDnsTarget::Missing(reason)) => {
                        return Err(RefreshError::Failed(reason));
                    }
                    TargetIngress::Ingress { idx, .. }
                    | TargetIngress::ManualDns(ManualDnsTarget::Live { idx, .. }) => idx,
                };
                self.capability().map_err(RefreshError::Failed)?;
                if row.suspended {
                    return Err(failed("WireGuard: waiting for foreground recovery"));
                }
                #[cfg(test)]
                {
                    self.refresh_attempts.fetch_add(1, Ordering::Relaxed);
                    if self.fail_refresh.load(Ordering::Relaxed) {
                        return Err(failed("WireGuard: test refresh failed"));
                    }
                }
                let claimed = self.claim_refresh(&mut row.routes[idx], wait, claim_id, owner);
                RefreshPlan::Targeted {
                    claimed,
                    start_lifecycle,
                }
            } else {
                let Some(row) = policy.rows.get_mut(id) else {
                    return Err(failed("WireGuard: gateway route is missing"));
                };
                if let Some(reason) = &row.gateway_refusal {
                    return Err(RefreshError::Failed(reason.clone()));
                }
                self.capability().map_err(RefreshError::Failed)?;
                if row.suspended {
                    return Err(failed("WireGuard: waiting for foreground recovery"));
                }
                if row.routes.is_empty() {
                    let reason = row
                        .ingress_refusals
                        .last()
                        .map(|refusal| refusal.reason.clone())
                        .unwrap_or_else(|| "WireGuard: no active ingress to refresh".into());
                    return Err(RefreshError::Failed(reason));
                }
                #[cfg(test)]
                {
                    self.refresh_attempts.fetch_add(1, Ordering::Relaxed);
                    if self.fail_refresh.load(Ordering::Relaxed) {
                        return Err(failed("WireGuard: test refresh failed"));
                    }
                }
                let claimed = row
                    .routes
                    .iter_mut()
                    .map(|ingress| self.claim_refresh(ingress, wait, claim_id, owner))
                    .collect();
                RefreshPlan::GatewayWide {
                    claimed,
                    start_lifecycle,
                }
            }
        };

        let (start_lifecycle, total, claimed_pairs, wait_result) = match plan {
            RefreshPlan::Targeted {
                claimed,
                start_lifecycle,
            } => {
                let pair = (claimed.instance, claimed.refresh_id);
                let mut guard = ClaimGuard::new(&self.policy, id, claim_id, vec![pair]);
                let outcome = drive_targeted_wait(claimed.result, wait)
                    .await
                    .map(|()| vec![pair]);
                (
                    start_lifecycle,
                    1usize,
                    guard.take_or_finish(&outcome, self, owner, start_lifecycle),
                    outcome,
                )
            }
            RefreshPlan::GatewayWide {
                claimed,
                start_lifecycle,
            } => {
                let total = claimed.len();
                let pairs = claimed
                    .iter()
                    .map(|item| (item.instance, item.refresh_id))
                    .collect::<Vec<_>>();
                let mut guard = ClaimGuard::new(&self.policy, id, claim_id, pairs);
                let outcome = drive_gateway_wide_wait(claimed, wait).await;
                (
                    start_lifecycle,
                    total,
                    guard.take_or_finish(&outcome, self, owner, start_lifecycle),
                    outcome,
                )
            }
        };

        let answered_pairs = wait_result?;
        let mut guard = ClaimGuard::new(&self.policy, id, claim_id, claimed_pairs);

        #[cfg(test)]
        {
            let barrier = self.post_answer_barrier.lock().unwrap().take();
            if let Some((reached, release)) = barrier {
                reached.notify_one();
                let _ = release.acquire().await;
            }
        }

        guard.disarm();
        {
            let mut policy = self.policy.lock().unwrap();
            if let Some(row) = policy.rows.get_mut(id) {
                for &(instance, refresh_id) in &guard.claimed {
                    let Some(ingress) = row.routes.iter_mut().find(|r| r.instance == instance)
                    else {
                        continue;
                    };
                    let Some(refresh) = &mut ingress.refresh else {
                        continue;
                    };
                    if refresh.refresh_id != refresh_id {
                        continue;
                    }
                    refresh.active_claims.remove(&claim_id);
                    refresh.retry_claims.remove(&owner);
                    clear_if_answered_and_unclaimed(ingress);
                }
            }
            if self.lifecycle.load(Ordering::Acquire) != start_lifecycle {
                return Err(failed("WireGuard: tunnel refresh superseded by suspend"));
            }
            if let Some(target_origin) = origin {
                let expected_instance = guard.claimed.first().map(|(instance, _)| *instance);
                let still_matches = match resolve_target_ingress(&policy, id, target_origin, true) {
                    TargetIngress::Ingress { idx, instance }
                    | TargetIngress::ManualDns(ManualDnsTarget::Live { idx, instance }) => {
                        Some(instance) == expected_instance
                            && policy
                                .rows
                                .get(id)
                                .and_then(|row| row.routes.get(idx))
                                .is_some_and(|ingress| !ingress.is_closed())
                    }
                    _ => false,
                };
                if !still_matches {
                    return Err(failed("WireGuard: ingress route changed during refresh"));
                }
            } else {
                let any_live_answered = policy.rows.get(id).is_some_and(|row| {
                    answered_pairs.iter().any(|(instance, _)| {
                        row.routes
                            .iter()
                            .any(|ingress| ingress.instance == *instance && !ingress.is_closed())
                    })
                });
                if !any_live_answered {
                    return Err(failed("WireGuard: ingress route changed during refresh"));
                }
            }
        }

        let answered = answered_pairs.len();
        if origin.is_none() && answered < total {
            tracing::warn!(
                gateway = %id,
                answered,
                total,
                "gateway refresh answered by some ingresses; the rest keep refreshing"
            );
        }
        tracing::info!(
            gateway = %id,
            answered,
            total,
            "gateway ingress refresh authenticated"
        );
        Ok(())
    }

    /// Resolves once the gateway has a refresh answered for the next
    /// attempt to join and none failed; at once when one already is.
    #[cfg(test)]
    pub(crate) async fn refresh_answered(&self, id: &str) {
        self.refresh_answered_for_origin(id, None, RefreshOwner::GATEWAY_DIRECT)
            .await;
    }

    /// Resolves once a refresh claimed by `owner` for `origin` (or any ingress
    /// of `id` when `origin` is `None`) has answered without error; a failed
    /// refresh keeps waiting so retries preserve their backoff.
    pub(crate) async fn refresh_answered_for_origin(
        &self,
        id: &str,
        origin: Option<&str>,
        owner: RefreshOwner,
    ) {
        if let Some(target_origin) = origin {
            let mut expected_instance: Option<u64> = None;
            loop {
                let state = {
                    let policy = self.policy.lock().unwrap();
                    match resolve_target_ingress(&policy, id, target_origin, true) {
                        TargetIngress::Unprotected => return,
                        TargetIngress::Ingress { idx, instance }
                        | TargetIngress::ManualDns(ManualDnsTarget::Live { idx, instance }) => {
                            if let Some(prev) = expected_instance {
                                if prev != instance {
                                    None
                                } else {
                                    policy
                                        .rows
                                        .get(id)
                                        .and_then(|row| row.routes.get(idx))
                                        .and_then(|ingress| ingress.refresh.as_ref())
                                        .filter(|refresh| refresh.is_claimed_by(owner))
                                        .map(|refresh| (refresh.answer(), refresh.result.clone()))
                                }
                            } else {
                                expected_instance = Some(instance);
                                policy
                                    .rows
                                    .get(id)
                                    .and_then(|row| row.routes.get(idx))
                                    .and_then(|ingress| ingress.refresh.as_ref())
                                    .filter(|refresh| refresh.is_claimed_by(owner))
                                    .map(|refresh| (refresh.answer(), refresh.result.clone()))
                            }
                        }
                        TargetIngress::NoRow
                        | TargetIngress::Invalid(_)
                        | TargetIngress::Closed
                        | TargetIngress::Missing(_)
                        | TargetIngress::ConflictingOwner
                        | TargetIngress::ManualDns(
                            ManualDnsTarget::Closed | ManualDnsTarget::Missing(_),
                        ) => None,
                    }
                };
                match state {
                    Some((Some(Ok(())), _)) => return,
                    Some((Some(Err(_)), _)) | None => return futures::future::pending().await,
                    Some((None, result)) => {
                        let _ = result.await;
                    }
                }
            }
        }

        loop {
            let refreshes = self
                .policy
                .lock()
                .unwrap()
                .rows
                .get(id)
                .map(|row| {
                    row.routes
                        .iter()
                        .filter_map(|ingress| ingress.refresh.clone())
                        .filter(|refresh| refresh.is_claimed_by(owner))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let answers = refreshes
                .iter()
                .map(InflightRefresh::answer)
                .collect::<Vec<_>>();
            if answers.iter().any(|answer| matches!(answer, Some(Err(_)))) {
                return futures::future::pending().await;
            }
            if answers.iter().any(|answer| matches!(answer, Some(Ok(())))) {
                return;
            }
            if refreshes.is_empty() {
                return futures::future::pending().await;
            }
            let _ =
                futures::future::select_all(refreshes.into_iter().map(|refresh| refresh.result))
                    .await;
        }
    }

    /// Release retry claims held by `owner` across `id`'s ingresses when a
    /// recovery worker exits, clearing answered refreshes that have no other
    /// remaining owners.
    pub(crate) fn release_owner_claims(&self, id: &str, owner: RefreshOwner) {
        let mut policy = self.policy.lock().unwrap();
        let Some(row) = policy.rows.get_mut(id) else {
            return;
        };
        for ingress in &mut row.routes {
            let Some(refresh) = &mut ingress.refresh else {
                continue;
            };
            if refresh.retry_claims.remove(&owner) {
                clear_if_answered_and_unclaimed(ingress);
            }
        }
    }

    fn spawn_inflight_refresh(
        &self,
        ingress: &Ingress,
        wait: Duration,
        claim: Option<(u64, RefreshOwner)>,
    ) -> InflightRefresh {
        let task = self
            .runtime
            .spawn(self.start_refresh(&ingress.id, ingress.route.tunnel.clone()));
        let abort = task.abort_handle();
        let result = async move {
            task.await
                .unwrap_or_else(|error| Err(format!("WireGuard: tunnel refresh stopped: {error}")))
        }
        .boxed()
        .shared();
        let mut active_claims = BTreeMap::new();
        if let Some((claim_id, owner)) = claim {
            active_claims.insert(claim_id, owner);
        }
        InflightRefresh {
            refresh_id: next_refresh_id(),
            result,
            task: abort,
            partial_deadline: tokio::time::Instant::now() + wait,
            active_claims,
            retry_claims: BTreeSet::new(),
        }
    }

    /// Start an unclaimed background refresh when none is running or answered
    /// for this foreground period. Existing running refreshes and answered
    /// refreshes keep their claims and deadlines untouched.
    fn warm_refresh(&self, ingress: &mut Ingress, wait: Duration) {
        if let Some(current) = &ingress.refresh {
            match current.answer() {
                None | Some(Ok(())) => return,
                Some(Err(_)) => {}
            }
        }
        ingress.refresh = Some(self.spawn_inflight_refresh(ingress, wait, None));
    }

    /// Join an in-flight refresh or a claimed kept answer, or start a fresh
    /// refresh when there is none, it failed, or it is an unclaimed late answer.
    fn claim_refresh(
        &self,
        ingress: &mut Ingress,
        wait: Duration,
        claim_id: u64,
        owner: RefreshOwner,
    ) -> ClaimedRefresh {
        if let Some(current) = &mut ingress.refresh {
            match current.answer() {
                None => {
                    current.active_claims.insert(claim_id, owner);
                    return ClaimedRefresh {
                        instance: ingress.instance,
                        refresh_id: current.refresh_id,
                        result: current.result.clone(),
                        partial_deadline: current.partial_deadline,
                    };
                }
                Some(Ok(())) if current.has_any_claim() => {
                    current.active_claims.insert(claim_id, owner);
                    return ClaimedRefresh {
                        instance: ingress.instance,
                        refresh_id: current.refresh_id,
                        result: current.result.clone(),
                        partial_deadline: current.partial_deadline,
                    };
                }
                Some(_) => {}
            }
        }
        let refresh = self.spawn_inflight_refresh(ingress, wait, Some((claim_id, owner)));
        let claimed = ClaimedRefresh {
            instance: ingress.instance,
            refresh_id: refresh.refresh_id,
            result: refresh.result.clone(),
            partial_deadline: refresh.partial_deadline,
        };
        ingress.refresh = Some(refresh);
        claimed
    }

    fn start_refresh(
        &self,
        ingress_id: &str,
        tunnel: Tunnel,
    ) -> BoxFuture<'static, Result<(), String>> {
        #[cfg(test)]
        {
            self.refresh_calls.fetch_add(1, Ordering::AcqRel);
            *self
                .per_ingress_calls
                .lock()
                .unwrap()
                .entry(ingress_id.to_string())
                .or_insert(0) += 1;
            if !self.real_refresh.load(Ordering::Acquire) {
                let scripted = self
                    .refresh_scripts
                    .lock()
                    .unwrap()
                    .get_mut(ingress_id)
                    .and_then(std::collections::VecDeque::pop_front);
                if let Some(step) = scripted {
                    return async move {
                        if let Some(started) = step.started {
                            started.notify_one();
                        }
                        if let Some(gate) = step.gate {
                            let _ = gate.acquire().await;
                        }
                        step.result
                    }
                    .boxed();
                }
                let gate = Arc::clone(&self.refresh_gate.lock().unwrap());
                let fails = self.refresh_fails.load(Ordering::Acquire);
                return async move {
                    let _ = gate.acquire().await;
                    if fails {
                        return Err("WireGuard: test tunnel refresh failed".into());
                    }
                    Ok(())
                }
                .boxed();
            }
        }
        #[cfg(not(test))]
        let _ = ingress_id;
        refresh_tunnel(tunnel).boxed()
    }

    pub(crate) fn require_destination(&self, id: &str, origin: &str) -> Result<(), String> {
        let policy = self.policy.lock().unwrap();
        let target = resolve_target_ingress(&policy, id, origin, true);
        match target {
            TargetIngress::NoRow => {
                return Err("WireGuard: gateway transport is no longer available".into());
            }
            TargetIngress::Invalid(reason) => return Err(reason),
            TargetIngress::Unprotected | TargetIngress::ManualDns(_) => return Ok(()),
            TargetIngress::Ingress { .. }
            | TargetIngress::Closed
            | TargetIngress::Missing(_)
            | TargetIngress::ConflictingOwner => {}
        }
        let Some(row) = policy.rows.get(id) else {
            return Err("WireGuard: gateway transport is no longer available".into());
        };
        self.capability()?;
        if row.suspended {
            return Err("WireGuard: waiting for foreground recovery".into());
        }
        if policy
            .retiring
            .iter()
            .any(|(gateway, fence)| gateway == id && !fence.is_cancelled())
        {
            return Err("WireGuard: previous connections are still closing".into());
        }
        match target {
            TargetIngress::Ingress { .. } => Ok(()),
            TargetIngress::Closed => Err(format!("WireGuard: {STOPPED}")),
            TargetIngress::Missing(reason) => Err(reason),
            TargetIngress::ConflictingOwner => Err(CONFLICTING_OWNER.into()),
            TargetIngress::NoRow
            | TargetIngress::Invalid(_)
            | TargetIngress::Unprotected
            | TargetIngress::ManualDns(_) => unreachable!("handled above"),
        }
    }

    pub(crate) fn view(
        &self,
        id: &str,
    ) -> (
        Option<String>,
        Vec<chan_server::WireguardIngressStatus>,
        Option<String>,
    ) {
        let policy = self.policy.lock().unwrap();
        let Some(row) = policy.rows.get(id) else {
            return (None, Vec::new(), None);
        };
        let mut ingresses: Vec<_> = row
            .routes
            .iter()
            .map(|ingress| chan_server::WireguardIngressStatus {
                id: ingress
                    .id
                    .strip_prefix(&format!("{id}/"))
                    .unwrap_or(&ingress.id)
                    .to_string(),
                status: if ingress.is_closed() {
                    STOPPED
                } else {
                    match ingress.route.tunnel.status().handshake {
                        chan_wireguard::HandshakeState::Live(_) => "connected",
                        chan_wireguard::HandshakeState::Never => "connecting",
                        chan_wireguard::HandshakeState::Lost(_) => "disconnected",
                    }
                }
                .into(),
            })
            .collect();
        ingresses.extend(row.ingress_refusals.iter().map(|refusal| {
            chan_server::WireguardIngressStatus {
                id: refusal
                    .id
                    .strip_prefix(&format!("{id}/"))
                    .unwrap_or(&refusal.id)
                    .to_string(),
                status: refusal.reason.clone(),
            }
        }));
        let status = ingresses
            .iter()
            .find(|ingress| ingress.status == STOPPED)
            .or_else(|| {
                ingresses
                    .iter()
                    .find(|ingress| ingress.status != "connected")
            })
            .or_else(|| ingresses.first())
            .map(|ingress| ingress.status.clone());
        let refusal = row
            .gateway_refusal
            .clone()
            .or_else(|| row.ingress_refusals.last().map(|r| r.reason.clone()))
            .filter(|_| row.configured);
        (status, ingresses, refusal)
    }

    #[cfg(test)]
    pub(crate) fn mark_closed_for_test(&self, gateway_id: &str, ingress_id: &str) {
        let mut policy = self.policy.lock().unwrap();
        let ingress = policy
            .rows
            .get_mut(gateway_id)
            .expect("test gateway row")
            .routes
            .iter_mut()
            .find(|route| route.id == ingress_id)
            .expect("test ingress");
        ingress.test_closed = true;
    }

    #[cfg(test)]
    pub(crate) fn ingress_instances(&self, gateway_id: &str) -> Vec<(String, u64)> {
        self.policy
            .lock()
            .unwrap()
            .rows
            .get(gateway_id)
            .map(|row| {
                row.routes
                    .iter()
                    .map(|route| (route.id.clone(), route.instance))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn hold_retirement_for_test(&self, gateway_id: &str) -> CancellationToken {
        let fence = CancellationToken::new();
        self.policy
            .lock()
            .unwrap()
            .retiring
            .push((gateway_id.into(), fence.clone()));
        fence
    }

    #[cfg(test)]
    pub(crate) fn ingress_tunnels_for_test(&self, gateway_id: &str) -> Vec<(String, Tunnel)> {
        self.policy
            .lock()
            .unwrap()
            .rows
            .get(gateway_id)
            .map(|row| {
                row.routes
                    .iter()
                    .map(|route| (route.id.clone(), route.route.tunnel.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) async fn shut_down_ingress_for_test(&self, gateway_id: &str, ingress_id: &str) {
        let tunnel = {
            let policy = self.policy.lock().unwrap();
            policy
                .rows
                .get(gateway_id)
                .expect("test gateway row")
                .routes
                .iter()
                .find(|route| route.id == ingress_id)
                .expect("test ingress")
                .route
                .tunnel
                .clone()
        };
        let (scratch, _) = ConnectProxy::bind_authenticated(
            Vec::new(),
            "127.0.0.1:0".parse().expect("loopback socket"),
        )
        .await
        .unwrap();
        let scratch = Arc::new(scratch);
        let _install = scratch
            .replace_protected_routes(
                vec![(
                    "kill".into(),
                    ProxyRoute {
                        tunnel: tunnel.clone(),
                        hosts: Vec::new(),
                    },
                )],
                ProtectedDestinations::default(),
            )
            .unwrap();
        let retirement = scratch
            .replace_protected_routes(Vec::new(), ProtectedDestinations::default())
            .unwrap();
        retirement.wait().await;
        assert!(tunnel.is_closed());
    }
}

struct ClaimedRefresh {
    instance: u64,
    refresh_id: u64,
    result: RefreshResult,
    partial_deadline: tokio::time::Instant,
}

enum RefreshPlan {
    Targeted {
        claimed: ClaimedRefresh,
        start_lifecycle: u64,
    },
    GatewayWide {
        claimed: Vec<ClaimedRefresh>,
        start_lifecycle: u64,
    },
}

struct ClaimGuard<'a> {
    policy: &'a Mutex<Policy>,
    gateway_id: String,
    claim_id: u64,
    claimed: Vec<(u64, u64)>,
    armed: bool,
}

impl<'a> ClaimGuard<'a> {
    fn new(
        policy: &'a Mutex<Policy>,
        gateway_id: &str,
        claim_id: u64,
        claimed: Vec<(u64, u64)>,
    ) -> Self {
        Self {
            policy,
            gateway_id: gateway_id.to_string(),
            claim_id,
            claimed,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Consume this guard after the wait completes: on `Ok`, hand ownership of
    /// the claimed pairs to the post-answer phase; on `TimedOut`, convert
    /// active claims into retry claims for `owner` when the lifecycle matches;
    /// on `Failed`, drop only `claim_id` while leaving failed answers visible.
    fn take_or_finish<T>(
        &mut self,
        outcome: &Result<T, RefreshError>,
        fabric: &Fabric,
        owner: RefreshOwner,
        start_lifecycle: u64,
    ) -> Vec<(u64, u64)> {
        self.disarm();
        match outcome {
            Ok(_) => std::mem::take(&mut self.claimed),
            Err(RefreshError::TimedOut) => {
                let mut policy = self.policy.lock().unwrap();
                let same_lifecycle = fabric.lifecycle.load(Ordering::Acquire) == start_lifecycle;
                if let Some(row) = policy.rows.get_mut(&self.gateway_id) {
                    for &(instance, refresh_id) in &self.claimed {
                        let Some(ingress) = row.routes.iter_mut().find(|r| r.instance == instance)
                        else {
                            continue;
                        };
                        let closed = ingress.is_closed();
                        let Some(refresh) = &mut ingress.refresh else {
                            continue;
                        };
                        if refresh.refresh_id != refresh_id {
                            continue;
                        }
                        refresh.active_claims.remove(&self.claim_id);
                        if same_lifecycle && !closed {
                            refresh.retry_claims.insert(owner);
                        } else {
                            clear_if_answered_and_unclaimed(ingress);
                        }
                    }
                }
                Vec::new()
            }
            Err(RefreshError::Failed(_)) => {
                let mut policy = self.policy.lock().unwrap();
                if let Some(row) = policy.rows.get_mut(&self.gateway_id) {
                    for &(instance, refresh_id) in &self.claimed {
                        let Some(ingress) = row.routes.iter_mut().find(|r| r.instance == instance)
                        else {
                            continue;
                        };
                        let Some(refresh) = &mut ingress.refresh else {
                            continue;
                        };
                        if refresh.refresh_id != refresh_id {
                            continue;
                        }
                        refresh.active_claims.remove(&self.claim_id);
                        refresh.retry_claims.remove(&owner);
                        // Drop an answered Ok(()) once this owner releases its last claim so
                        // a later gateway-wide error backoff never wakes immediately on a
                        // stale Ok(()) sibling, while keeping Some(Err(_)) visible as non-answer.
                        if matches!(refresh.answer(), Some(Ok(()))) && !refresh.has_any_claim() {
                            ingress.refresh = None;
                        }
                    }
                }
                Vec::new()
            }
        }
    }
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(mut policy) = self.policy.lock() else {
            return;
        };
        let Some(row) = policy.rows.get_mut(&self.gateway_id) else {
            return;
        };
        for &(instance, refresh_id) in &self.claimed {
            let Some(ingress) = row.routes.iter_mut().find(|r| r.instance == instance) else {
                continue;
            };
            let Some(refresh) = &mut ingress.refresh else {
                continue;
            };
            if refresh.refresh_id != refresh_id {
                continue;
            }
            refresh.active_claims.remove(&self.claim_id);
            clear_if_answered_and_unclaimed(ingress);
        }
    }
}

fn clear_if_answered_and_unclaimed(ingress: &mut Ingress) {
    if ingress
        .refresh
        .as_ref()
        .is_some_and(|refresh| refresh.answer().is_some() && !refresh.has_any_claim())
    {
        ingress.refresh = None;
    }
}

async fn drive_targeted_wait(
    target_result: RefreshResult,
    wait: Duration,
) -> Result<(), RefreshError> {
    let call_deadline = tokio::time::Instant::now() + wait;
    let sleep = tokio::time::sleep_until(call_deadline);
    tokio::pin!(sleep);
    let mut target = target_result.clone();
    tokio::select! {
        biased;
        answer = &mut target => match answer {
            Ok(()) => Ok(()),
            Err(error) => Err(RefreshError::Failed(error)),
        },
        () = &mut sleep => match target_result.now_or_never() {
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(RefreshError::Failed(error)),
            None => Err(RefreshError::TimedOut),
        },
    }
}

async fn drive_gateway_wide_wait(
    targets: Vec<ClaimedRefresh>,
    wait: Duration,
) -> Result<Vec<(u64, u64)>, RefreshError> {
    let call_deadline = tokio::time::Instant::now() + wait;
    let mut answered = Vec::new();
    let mut pending: HashMap<usize, (u64, u64, tokio::time::Instant)> =
        HashMap::with_capacity(targets.len());
    let mut futures = futures::stream::FuturesUnordered::new();

    for (idx, target) in targets.into_iter().enumerate() {
        pending.insert(
            idx,
            (target.instance, target.refresh_id, target.partial_deadline),
        );
        futures.push(async move { (idx, target.result.await) });
    }

    while !pending.is_empty() {
        let active_deadline = if answered.is_empty() {
            call_deadline
        } else {
            pending
                .values()
                .map(|(_, _, deadline)| *deadline)
                .max()
                .unwrap_or(call_deadline)
                .min(call_deadline)
        };
        let sleep = tokio::time::sleep_until(active_deadline);
        tokio::pin!(sleep);
        tokio::select! {
            biased;
            next = futures::StreamExt::next(&mut futures) => match next {
                Some((idx, Ok(()))) => {
                    if let Some((instance, refresh_id, _)) = pending.remove(&idx) {
                        answered.push((instance, refresh_id));
                    }
                }
                Some((_, Err(error))) => return Err(RefreshError::Failed(error)),
                None => break,
            },
            () = &mut sleep => {
                // Drain every ready completion before returning partial success
                // or timeout so a failure on the expiry tick is never masked.
                while let Some(next) = futures::StreamExt::next(&mut futures)
                    .now_or_never()
                    .flatten()
                {
                    match next {
                        (idx, Ok(())) => {
                            if let Some((instance, refresh_id, _)) = pending.remove(&idx) {
                                answered.push((instance, refresh_id));
                            }
                        }
                        (_, Err(error)) => return Err(RefreshError::Failed(error)),
                    }
                }
                if pending.is_empty() {
                    break;
                }
                if answered.is_empty() {
                    return Err(RefreshError::TimedOut);
                }
                break;
            }
        }
    }

    Ok(answered)
}

#[derive(Debug, PartialEq, Eq)]
enum ManualDnsTarget {
    Live { idx: usize, instance: u64 },
    Closed,
    Missing(String),
}

#[derive(Debug, PartialEq, Eq)]
enum TargetIngress {
    NoRow,
    Invalid(String),
    Unprotected,
    Ingress { idx: usize, instance: u64 },
    Closed,
    Missing(String),
    ConflictingOwner,
    ManualDns(ManualDnsTarget),
}

enum ParsedHost<'a> {
    Ip(IpAddr),
    Name(&'a str),
}

/// Classify `origin` against the global proxy routing table without performing
/// host DNS under the policy lock. Mirrors `ConnectProxy::Routing::select`.
fn resolve_target_ingress(
    policy: &Policy,
    id: &str,
    origin: &str,
    bypass_loopback: bool,
) -> TargetIngress {
    let Some(target_row) = policy.rows.get(id) else {
        return TargetIngress::NoRow;
    };
    let url = match url::Url::parse(origin) {
        Ok(url) => url,
        Err(error) => return TargetIngress::Invalid(error.to_string()),
    };
    let host = match url.host() {
        Some(url::Host::Ipv4(ip)) => ParsedHost::Ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => ParsedHost::Ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(name)) if !name.is_empty() => ParsedHost::Name(name),
        _ => return TargetIngress::Invalid("WireGuard: destination has no host".into()),
    };
    if !target_row.configured {
        return TargetIngress::Unprotected;
    }
    if bypass_loopback {
        let is_loopback = match host {
            ParsedHost::Name(name) => name.eq_ignore_ascii_case("localhost"),
            ParsedHost::Ip(ip) => {
                ip == IpAddr::V4(Ipv4Addr::LOCALHOST) || ip == IpAddr::V6(Ipv6Addr::LOCALHOST)
            }
        };
        if is_loopback {
            return TargetIngress::Unprotected;
        }
    }

    let mut ordered_rows: Vec<(&str, &Row)> = policy
        .rows
        .iter()
        .map(|(gw_id, row)| (gw_id.as_str(), row))
        .collect();
    ordered_rows.sort_by_key(|(_, row)| row.order);

    match host {
        ParsedHost::Name(name) => {
            let stripped = name.strip_suffix('.').unwrap_or(name);
            if is_dns_name(stripped) {
                for (owner_gw, row) in &ordered_rows {
                    for (idx, ingress) in row.routes.iter().enumerate() {
                        if ingress
                            .route
                            .hosts
                            .iter()
                            .any(|mapped| proxy_host_matches(&mapped.name, stripped))
                        {
                            if *owner_gw != id {
                                return TargetIngress::ConflictingOwner;
                            }
                            return if ingress.is_closed() {
                                TargetIngress::Closed
                            } else {
                                TargetIngress::Ingress {
                                    idx,
                                    instance: ingress.instance,
                                }
                            };
                        }
                    }
                }
            }
            let protected_host = policy
                .retained
                .hosts
                .iter()
                .chain(target_row.protection.hosts.iter())
                .any(|pattern| proxy_host_matches(pattern, stripped));
            if protected_host {
                return TargetIngress::Missing(missing_reason_for_row(target_row, Some(stripped)));
            }
        }
        ParsedHost::Ip(ip) => {
            // Pass A: exact IP family across all gateways and routes in global order.
            for (owner_gw, row) in &ordered_rows {
                for (idx, ingress) in row.routes.iter().enumerate() {
                    if ingress
                        .route
                        .tunnel
                        .allowed_ips()
                        .iter()
                        .any(|cidr| cidr.contains(ip))
                    {
                        if *owner_gw != id {
                            return TargetIngress::ConflictingOwner;
                        }
                        return if ingress.is_closed() {
                            TargetIngress::Closed
                        } else {
                            TargetIngress::Ingress {
                                idx,
                                instance: ingress.instance,
                            }
                        };
                    }
                }
            }
            // Pass B: IPv4-mapped IPv6 aliases across all gateways and routes.
            for (owner_gw, row) in &ordered_rows {
                for (idx, ingress) in row.routes.iter().enumerate() {
                    if ingress
                        .route
                        .tunnel
                        .allowed_ips()
                        .iter()
                        .any(|cidr| admitted_alias(cidr, ip).is_some())
                    {
                        if *owner_gw != id {
                            return TargetIngress::ConflictingOwner;
                        }
                        return if ingress.is_closed() {
                            TargetIngress::Closed
                        } else {
                            TargetIngress::Ingress {
                                idx,
                                instance: ingress.instance,
                            }
                        };
                    }
                }
            }
            let retained_match = crate::wireguard_keys::cidrs(&policy.retained.networks)
                .is_some_and(|nets| nets.iter().any(|net| protected_address(net, ip)));
            let row_match = crate::wireguard_keys::cidrs(&target_row.protection.networks)
                .is_some_and(|nets| nets.iter().any(|net| protected_address(net, ip)));
            if retained_match || row_match {
                return TargetIngress::Missing(missing_reason_for_row(target_row, None));
            }
        }
    }

    // Fail closed for both hostnames and literal IPs when a configured row has
    // not yet learned any protected destinations.
    if target_row.configured && target_row.protection.is_empty() {
        return TargetIngress::Missing(missing_reason_for_row(target_row, None));
    }

    // Manual wg-quick gateways without explicit wireguard_hosts cannot predict
    // whether an unmapped hostname resolves into AllowedIPs without host DNS.
    if matches!(host, ParsedHost::Name(_)) && target_row.configured && target_row.manual_no_hosts {
        if let Some(reason) = &target_row.gateway_refusal {
            return TargetIngress::ManualDns(ManualDnsTarget::Missing(reason.clone()));
        }
        if target_row.routes.len() == 1 {
            let ingress = &target_row.routes[0];
            return if ingress.is_closed() {
                TargetIngress::ManualDns(ManualDnsTarget::Closed)
            } else {
                TargetIngress::ManualDns(ManualDnsTarget::Live {
                    idx: 0,
                    instance: ingress.instance,
                })
            };
        }
        let reason = target_row
            .ingress_refusals
            .last()
            .map(|refusal| refusal.reason.clone())
            .unwrap_or_else(|| "WireGuard: no active ingress for this destination".into());
        return TargetIngress::ManualDns(ManualDnsTarget::Missing(reason));
    }

    TargetIngress::Unprotected
}

fn missing_reason_for_row(row: &Row, matched_host: Option<&str>) -> String {
    if let Some(reason) = &row.gateway_refusal {
        return reason.clone();
    }
    if let Some(host) = matched_host {
        if let Some(refusal) = row.ingress_refusals.iter().find(|refusal| {
            refusal
                .hosts
                .iter()
                .any(|route| proxy_host_matches(&route.name, host))
        }) {
            return refusal.reason.clone();
        }
    }
    if let Some(refusal) = row.ingress_refusals.last() {
        return refusal.reason.clone();
    }
    "WireGuard: no active ingress for this destination".into()
}

// An explicit mapped-v6 range also names its IPv4 spelling; a generic IPv6
// range such as ::/0 keeps its family meaning instead of capturing IPv4.
fn admitted_alias(network: &chan_wireguard::config::Cidr, address: IpAddr) -> Option<IpAddr> {
    let alias = match address {
        IpAddr::V4(address) => match network.addr {
            IpAddr::V6(prefix) if network.prefix >= 96 && prefix.to_ipv4_mapped().is_some() => {
                Some(IpAddr::V6(address.to_ipv6_mapped()))
            }
            _ => None,
        },
        IpAddr::V6(address) => address.to_ipv4_mapped().map(IpAddr::V4),
    }?;
    network.contains(alias).then_some(alias)
}

fn protected_address(network: &chan_wireguard::config::Cidr, address: IpAddr) -> bool {
    network.contains(address) || admitted_alias(network, address).is_some()
}

fn is_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

fn is_dns_name(host: &str) -> bool {
    is_name(host) && host.split('.').all(|label| !label.is_empty())
}

fn proxy_host_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_prefix("*.") {
        Some(suffix) => {
            let Some(head) = name.len().checked_sub(suffix.len() + 1) else {
                return false;
            };
            head > 0
                && name.as_bytes()[head] == b'.'
                && name[head + 1..].eq_ignore_ascii_case(suffix)
        }
        None => name.eq_ignore_ascii_case(pattern),
    }
}

/// A stale native session must not publish cookies or navigate after teardown.
#[derive(Clone)]
pub struct AccessGuard {
    state: Weak<crate::AppState>,
    id: String,
    gateway: String,
    generation: u64,
    #[cfg(any(test, feature = "test-support"))]
    test_epoch: Option<(String, Arc<AtomicU64>)>,
}

impl AccessGuard {
    /// Construct a synthetic protected origin for cookie epoch tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test_epoch(origin: &str, epoch: Arc<AtomicU64>) -> Self {
        Self {
            state: Weak::new(),
            id: String::new(),
            gateway: String::new(),
            generation: 0,
            test_epoch: Some((origin.to_string(), epoch)),
        }
    }

    pub(crate) fn new(
        state: &Arc<crate::AppState>,
        id: &str,
        gateway: &str,
        generation: u64,
    ) -> Result<Option<Self>, String> {
        let selected = state
            .store
            .lock()
            .unwrap()
            .get()
            .map_err(|error| error.to_string())?
            .gateways
            .into_iter()
            .find(|row| row.id == gateway)
            .ok_or("gateway was removed")?;
        Ok(configured(&selected).then(|| Self {
            state: Arc::downgrade(state),
            id: id.into(),
            gateway: gateway.into(),
            generation,
            #[cfg(any(test, feature = "test-support"))]
            test_epoch: None,
        }))
    }

    /// Hold the exact-origin writer until the native cookie callback completes.
    pub fn cookie_writer(&self, origin: &str) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        self.check(origin)?;
        self.state
            .upgrade()
            .ok_or("WireGuard: connection closed")?
            .cookie_writer(origin)
    }

    /// Capture the current foreground epoch before a native write.
    pub fn epoch(&self) -> Result<u64, String> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some((_, epoch)) = &self.test_epoch {
            return Ok(epoch.load(Ordering::Acquire) & !1);
        }
        let state = self.state.upgrade().ok_or("WireGuard: connection closed")?;
        let fabric = state
            .gateway_manager
            .fabric
            .get()
            .ok_or("WireGuard: transport is unavailable")?;
        Ok(fabric.resume_ticket() & !1)
    }

    /// Reject a write that crossed a background or policy transition.
    pub fn check_epoch(&self, origin: &str, epoch: u64) -> Result<(), String> {
        if self.epoch()? != epoch {
            return Err("WireGuard: request crossed a background transition".into());
        }
        self.check(origin)
    }

    /// Verify this connection still owns the protected origin.
    pub fn check(&self, origin: &str) -> Result<(), String> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some((expected, epoch)) = &self.test_epoch {
            if origin != expected || epoch.load(Ordering::Acquire) & 1 != 0 {
                return Err("WireGuard: protected origin is unavailable".into());
            }
            return Ok(());
        }
        let state = self.state.upgrade().ok_or("WireGuard: connection closed")?;
        if state.native_policy_generation(&self.id) != self.generation {
            return Err("WireGuard: connection was superseded".into());
        }
        let fabric = state
            .gateway_manager
            .fabric
            .get()
            .ok_or("WireGuard: transport is unavailable")?;
        fabric.require_destination(&self.gateway, origin)
    }
}

impl crate::config::WireguardEnrollment {
    /// Build each node's tunnel from one key read. No file is written.
    pub fn configs(
        &self,
        enrolled_key: &str,
    ) -> Result<Vec<chan_wireguard::config::Config>, String> {
        let invalid = || "WireGuard: invalid enrolled tunnel parameters".to_string();
        let addresses = crate::wireguard_keys::cidrs(&self.addresses)
            .filter(|v| !v.is_empty())
            .ok_or_else(invalid)?;
        let allowed_ips = crate::wireguard_keys::cidrs(&self.allowed_ips)
            .filter(|v| !v.is_empty())
            .ok_or_else(invalid)?;
        if self.persistent_keepalive == Some(0) {
            return Err(invalid());
        }
        crate::wireguard_keys::validate_ingresses(&self.ingresses, &allowed_ips)
            .map_err(|_| invalid())?;
        let private_key = crate::wireguard_keys::read_key_file(&self.key_file)?;
        if base64::engine::general_purpose::STANDARD
            .encode(chan_wireguard::x25519::PublicKey::from(&private_key).as_bytes())
            != enrolled_key
        {
            return Err("WireGuard: the key file does not hold the enrolled key; connect again to enroll it".into());
        }
        let preshared_key = crate::wireguard_keys::read_psk_file(
            &crate::wireguard_keys::psk_path_for_key_file(&self.key_file),
        )?;
        self.ingresses
            .iter()
            .map(|ingress| {
                Ok(chan_wireguard::config::Config {
                    private_key: private_key.clone(),
                    addresses: addresses.clone(),
                    mtu: None,
                    peer: chan_wireguard::config::Peer {
                        public_key: parse_public_key(&ingress.public_key).map_err(|_| invalid())?,
                        preshared_key,
                        endpoint: chan_wireguard::config::Endpoint::parse(&ingress.endpoint)
                            .map_err(|_| invalid())?,
                        allowed_ips: allowed_ips.clone(),
                        persistent_keepalive: self.persistent_keepalive,
                    },
                })
            })
            .collect()
    }
}

fn parse_public_key(value: &str) -> Result<chan_wireguard::x25519::PublicKey, ()> {
    let bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|_| ())?
        .try_into()
        .map_err(|_| ())?;
    Ok(chan_wireguard::x25519::PublicKey::from(bytes))
}

async fn refresh_tunnel(tunnel: Tunnel) -> Result<(), String> {
    tunnel
        .refresh()
        .await
        .map_err(|error| format!("WireGuard: authenticated tunnel refresh failed: {error}"))
}

/// Persist newly validated policy before admitting its destinations.
pub(crate) fn reconcile_saved(state: &crate::AppState, id: &str) -> Result<(), String> {
    let Some(fabric) = state.gateway_manager.fabric.get() else {
        return Ok(());
    };
    let mut store = state.store.lock().unwrap();
    let mut config = store.get().map_err(|error| error.to_string())?;
    if !state.gateway_manager.transport_ready(id) {
        fabric.deny(id)?;
        return Err("WireGuard: gateway teardown is still pending".into());
    }
    let gateway = config
        .gateways
        .iter_mut()
        .find(|gateway| gateway.id == id)
        .ok_or("gateway was removed")?;
    let prepared = prepare(gateway);
    prepared.validate()?;
    let changed = gateway.wireguard_protection != prepared.protection;
    gateway.wireguard_protection = prepared.protection.clone();
    let gateway = gateway.clone();
    if changed {
        store.save(&config).map_err(|error| error.to_string())?;
    }
    state
        .gateway_manager
        .invalidate_transport(id, fabric.route_change(id, &prepared, gateway.enabled));
    fabric.reconcile(&gateway, prepared)
}

pub(crate) fn invalidate_native<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    gateway: &str,
    change: RouteChange,
) {
    if change == RouteChange::None {
        return;
    }
    for id in state.invalidate_gateway_native(gateway) {
        let retired = state.remove_devserver(&id);
        // Only a policy/route change evicts `"main"` off the remote page;
        // restarting a stopped tunnel with identical routes keeps `"main"`
        // parked on DisconnectOverlay so reconnect recovers in place.
        if change == RouteChange::PolicyChanged {
            crate::navigation::leave_retired_connection(app, state, &id, retired.as_ref());
            stop_selected(app, state, &id);
        }
    }
    crate::refresh_launcher(app, state);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selected {
    pub(crate) id: String,
    origin: String,
    generation: u64,
    dispatch_id: Option<u64>,
    committed_gen: Option<u64>,
}

impl Selected {
    pub(crate) fn for_pending(
        id: String,
        origin: String,
        generation: u64,
        dispatch_id: u64,
    ) -> Self {
        Self {
            id,
            origin,
            generation,
            dispatch_id: Some(dispatch_id),
            committed_gen: None,
        }
    }

    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn mark_committed(&mut self, committed_gen: u64) {
        self.committed_gen = Some(committed_gen);
    }

    #[cfg(test)]
    fn can_stop(&self, state: &crate::AppState) -> bool {
        let taken = if self.committed_gen.is_some() {
            TakenWireguardSelections {
                pending: None,
                committed: Some(self.clone()),
            }
        } else {
            TakenWireguardSelections {
                pending: Some(self.clone()),
                committed: None,
            }
        };
        taken.can_stop_inner(state, None, false)
    }
}

/// Both retired WireGuard bindings (pending and committed) captured atomically
/// by `take_selected_wireguard_for` so `stop_selected` still recognizes and
/// evicts a surviving committed page if a same-origin reload rolls back before
/// the queued UI stop runs, while sparing any genuine successor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TakenWireguardSelections {
    pub(crate) pending: Option<Selected>,
    pub(crate) committed: Option<Selected>,
}

impl TakenWireguardSelections {
    fn should_stop(&self, state: &crate::AppState, window_url: Option<&url::Url>) -> bool {
        self.can_stop_inner(state, window_url, true)
    }

    fn can_stop_inner(
        &self,
        state: &crate::AppState,
        window_url: Option<&url::Url>,
        require_origin: bool,
    ) -> bool {
        let pending_policy_moved = self
            .pending
            .as_ref()
            .is_some_and(|sel| state.native_policy_generation(&sel.id) != sel.generation);
        let committed_policy_moved = self
            .committed
            .as_ref()
            .is_some_and(|sel| state.native_policy_generation(&sel.id) != sel.generation);
        if !pending_policy_moved && !committed_policy_moved {
            return false;
        }
        let window_origin = window_url.and_then(crate::navigation::http_origin);
        let mut nav = state
            .navigation_lock
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if nav.committed.selected_wireguard.is_some() {
            return false;
        }
        let committed_origin = nav
            .committed
            .url
            .as_ref()
            .and_then(crate::navigation::http_origin);
        let pending_origin = nav
            .pending
            .as_ref()
            .and_then(|pending| crate::navigation::http_origin(&pending.target_url));

        let matches_binding = |sel: &Selected| -> bool {
            if require_origin {
                let origin_matches = window_origin.as_deref() == Some(sel.origin.as_str())
                    || committed_origin.as_deref() == Some(sel.origin.as_str())
                    || pending_origin.as_deref() == Some(sel.origin.as_str());
                if !origin_matches {
                    return false;
                }
            }
            if let Some(sel_gen) = sel.committed_gen {
                nav.matches_retired_page(sel_gen, &sel.origin)
            } else if let Some(sel_dispatch) = sel.dispatch_id {
                nav.pending
                    .as_ref()
                    .is_some_and(|pending| pending.dispatch_id == sel_dispatch)
                    || nav.committed.last_committed_dispatch_id == Some(sel_dispatch)
            } else {
                false
            }
        };

        let retired_committed =
            committed_policy_moved && self.committed.as_ref().is_some_and(matches_binding);
        let retired_pending =
            pending_policy_moved && self.pending.as_ref().is_some_and(matches_binding);
        if retired_committed && nav.defer_retirement_for_successor() {
            return false;
        }
        (retired_committed || retired_pending)
            && nav.pending.as_ref().is_none_or(|p| p.target_revoked)
    }
}

#[cfg(test)]
pub(crate) fn select_for_test(state: &crate::AppState, id: &str, origin: &str) {
    let committed_gen = state.committed_gen();
    state.set_selected_wireguard_for_test(Some(Selected {
        id: id.to_string(),
        origin: origin.to_string(),
        generation: state.native_policy_generation(id),
        dispatch_id: None,
        committed_gen: Some(committed_gen),
    }));
}

pub(crate) fn stop_selected<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    id: &str,
) {
    use tauri::Manager;
    let Some(selected) = state.take_selected_wireguard_for(id) else {
        return;
    };
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let app_for_stop = app.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    let ui_closure = move || {
        let state = app_for_stop.state::<Arc<crate::AppState>>();
        let window_url = window.url().ok();
        // A queued return home must not replace a successor's navigation.
        if selected.should_stop(&state, window_url.as_ref()) {
            #[cfg(any(test, target_os = "ios", target_os = "android"))]
            if let Err(error) = state
                .platform()
                .and_then(|platform| platform.stop_webview_loading(window.label()))
            {
                tracing::warn!(%error, "stopping the WireGuard page failed");
            }
            // A stop may synchronously deliver callbacks that change ownership.
            if selected.should_stop(&state, window_url.as_ref()) {
                crate::navigation::send_main_home_on_ui_thread(&app_for_stop, &window, &state);
            }
        }
        let _ = send.send(());
    };
    #[cfg(test)]
    let scheduled = {
        let hook = state.main_thread_dispatch_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(Box::new(ui_closure))
        } else {
            app.run_on_main_thread(ui_closure)
                .map_err(|err| err.to_string())
        }
    };
    #[cfg(not(test))]
    let scheduled = app
        .run_on_main_thread(ui_closure)
        .map_err(|err| err.to_string());
    if let Err(error) = scheduled {
        tracing::warn!(%error, "dispatching WireGuard page stop failed");
        return;
    }
    tauri::async_runtime::spawn(async move {
        if tokio::time::timeout(Duration::from_secs(5), receive)
            .await
            .is_err()
        {
            tracing::warn!("WireGuard page stop remains pending; transport stays denied");
        }
    });
}

#[cfg(test)]
pub(crate) async fn navigate<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    conn: &crate::devserver::DevserverConn,
    window: tauri::WebviewWindow<R>,
    url: url::Url,
    epoch: Option<u64>,
) -> Result<(), String> {
    navigate_guarded(
        app,
        state,
        id,
        conn,
        window,
        url,
        NavigationFence {
            operation_epoch: epoch,
            reconnect: None,
            opened: None,
            claim: crate::state::NavigationClaim::Force,
            prepared_commit: None,
            departure_tx: None,
        },
    )
    .await
}

pub(crate) struct NavigationFence {
    pub operation_epoch: Option<u64>,
    pub reconnect: Option<(u64, u64)>,
    pub opened: Option<OpenedConnection>,
    pub claim: crate::state::NavigationClaim,
    pub prepared_commit: Option<crate::close_preflight::PreparedMobileCommit>,
    pub departure_tx: Option<tokio::sync::oneshot::Sender<bool>>,
}

/// The connection an Open looked up before it awaited the devserver: which
/// registration it was, and the row's policy generation then. The Open
/// navigates only while both still stand, so one that a disconnect or a
/// replacement overtook leaves `"main"` and its recorded page alone.
#[derive(Clone, Copy)]
pub(crate) struct OpenedConnection {
    pub serial: crate::devserver::ConnSerial,
    pub generation: u64,
}

pub(crate) async fn navigate_guarded<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    conn: &crate::devserver::DevserverConn,
    window: tauri::WebviewWindow<R>,
    url: url::Url,
    fence: NavigationFence,
) -> Result<(), String> {
    let access = conn
        .gateway
        .as_ref()
        .and_then(|gateway| gateway.access.clone());
    let origin = url.origin().ascii_serialization();
    let proxy_generation = state
        .gateway_manager
        .fabric
        .get()
        .map_or(0, |fabric| fabric.proxy_listener_generation());
    let target_transport_seed =
        if let Some((gateway_id, _, _)) = crate::gateway::parse_synthesized_id(id) {
            let ingress_instance = state
                .gateway_manager
                .fabric
                .get()
                .and_then(|fabric| fabric.target_ingress_instance(&gateway_id, &origin));
            Some(crate::state::PageTransportSeed {
                origin: origin.clone(),
                target: crate::state::PageTransportTarget::Gateway { gateway_id },
                proxy_generation,
                ingress_instance,
            })
        } else {
            Some(crate::state::PageTransportSeed {
                origin: origin.clone(),
                target: crate::state::PageTransportTarget::Direct {
                    devserver_id: id.to_string(),
                },
                proxy_generation,
                ingress_instance: None,
            })
        };
    let abort_restore = fence.prepared_commit.as_ref().map(|prep| {
        (
            prep.operation_id.clone(),
            prep.document_id.clone(),
            prep.committed_gen,
            prep.native_incarnation,
        )
    });
    let window_for_abort = window.clone();
    let app_for_main = app.clone();
    let state_for_main = Arc::clone(state);
    let id = id.to_string();
    let NavigationFence {
        operation_epoch,
        reconnect,
        opened,
        claim,
        prepared_commit,
        departure_tx,
    } = fence;
    let main_abort_restore = abort_restore.clone();
    let timeout = {
        #[cfg(test)]
        {
            state
                .navigate_guarded_timeout_for_test
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or(Duration::from_secs(5))
        }
        #[cfg(not(test))]
        {
            Duration::from_secs(5)
        }
    };
    let dispatch = crate::dispatch_on_main_thread_cancellable(app, Some(timeout), move || {
        let mut handed_to_commit = false;
        let window_for_main_abort = window.clone();
        let navigate = || -> Result<(), String> {
            if let Some(opened) = opened {
                if !state_for_main.devservers.is_serial(&id, opened.serial) {
                    return Err("the devserver connection changed while opening".into());
                }
            }
            if let Some(access) = &access {
                let epoch =
                    operation_epoch.ok_or("WireGuard: navigation has no operation epoch")?;
                access.check_epoch(&origin, epoch)?;
            }
            let effective_claim = if let Some((_, expected_epoch)) = reconnect {
                match claim {
                    crate::state::NavigationClaim::Exact(ticket) => {
                        if ticket.navigation_epoch != expected_epoch {
                            return Err("a newer navigation superseded the reconnect".to_string());
                        }
                        crate::state::NavigationClaim::Exact(ticket)
                    }
                    crate::state::NavigationClaim::Force => {
                        let current = state_for_main.capture_navigation_ticket();
                        if current.navigation_epoch != expected_epoch {
                            return Err("a newer navigation superseded the reconnect".to_string());
                        }
                        crate::state::NavigationClaim::Exact(current)
                    }
                }
            } else {
                claim
            };
            let target_selected_wireguard =
                access.map(|access| crate::state::StagedWireguardSelection {
                    id: id.clone(),
                    origin: origin.clone(),
                    generation: access.generation,
                });
            let meta = crate::state::StagedNavigationMeta {
                target_selected_wireguard,
                target_last_remote_origin: Some((origin, id.clone())),
                target_computers_error_page: false,
                target_transport_seed,
                pending_show_card: None,
                prepared_commit,
                departure_tx,
            };
            handed_to_commit = true;
            crate::navigate_main_on_ui_thread(
                &app_for_main,
                &window,
                &state_for_main,
                url,
                effective_claim,
                meta,
            )
            .map(|_dispatch_id| ())
        };
        // Abandon and a disconnect move the generation under the same lock,
        // so a navigation either lands first, where their teardown finds its
        // page, or does not land at all.
        let generation = reconnect
            .map(|(generation, _)| generation)
            .or(opened.map(|opened| opened.generation));
        let result = if let Some(generation) = generation {
            state_for_main
                .at_native_policy_generation(&id, generation, navigate)
                .ok_or_else(|| "the devserver connection was superseded".to_string())
                .and_then(|result| result)
        } else {
            navigate()
        };
        if result.is_err() && !handed_to_commit {
            if let Some((op_id, doc_id, committed_gen, native_incarnation)) = main_abort_restore {
                crate::close_preflight::restore_operation_if_same_document_unowned(
                    &state_for_main,
                    &window_for_main_abort,
                    native_incarnation,
                    committed_gen,
                    &op_id,
                    &doc_id,
                );
            }
        }
        result
    })
    .await;
    let restore_if_not_run = || {
        if let Some((op_id, doc_id, committed_gen, native_incarnation)) = abort_restore {
            crate::close_preflight::restore_operation_if_same_document_unowned(
                state,
                &window_for_abort,
                native_incarnation,
                committed_gen,
                &op_id,
                &doc_id,
            );
        }
    };
    match dispatch {
        Ok(inner) => inner,
        Err(crate::DispatchUiError::ScheduleFailed(err)) => {
            restore_if_not_run();
            Err(err)
        }
        Err(crate::DispatchUiError::Dropped) => {
            restore_if_not_run();
            Err("gateway navigation cancelled".to_string())
        }
        Err(crate::DispatchUiError::TimedOut) => {
            restore_if_not_run();
            Err("gateway navigation timed out".to_string())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chan_server::GatewayRegistry;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn host_matches(pattern: &str, host: &str) -> bool {
        proxy_host_matches(pattern, host.strip_suffix('.').unwrap_or(host))
    }

    fn gateway() -> Gateway {
        serde_json::from_value(
            serde_json::json!({"id":"gw-12345678", "url":"https://identity.example"}),
        )
        .unwrap()
    }

    fn manual(dir: &std::path::Path) -> Gateway {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("client.conf");
        std::fs::write(&path, format!("[Interface]\nPrivateKey = {}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n", base64::engine::general_purpose::STANDARD.encode([1u8;32]), base64::engine::general_purpose::STANDARD.encode([2u8;32]))).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway = gateway();
        gateway.wireguard = Some(path);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.private.example".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway
    }

    pub(crate) async fn fabric() -> Arc<Fabric> {
        let fabric = Fabric::bind().await.unwrap();
        fabric.set_capability(Ok(()));
        fabric
    }

    #[tokio::test]
    async fn native_clients_bypass_only_exact_loopback_and_do_not_follow_redirects() {
        let fabric = Fabric::bind_for_mobile().await.unwrap();
        let proxy = fabric.proxy_client();
        let client = proxy_client(&fabric);
        for secret in [proxy.password(), proxy.authorization()] {
            assert!(!format!("{client:?}").contains(secret));
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                let status = if headers.contains_key(reqwest::header::PROXY_AUTHORIZATION) {
                    reqwest::StatusCode::BAD_REQUEST
                } else {
                    reqwest::StatusCode::FOUND
                };
                (status, [("location", "/next")])
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for host in ["127.0.0.1", "[::1]", "LOCALHOST", "localhost.", "127.0.0.2"] {
            let uri = format!("wss://{host}:{port}/").parse().unwrap();
            assert_eq!(
                ws_route(&uri, Some(proxy)).unwrap().is_none(),
                !matches!(host, "localhost." | "127.0.0.2")
            );
        }

        let direct = format!("http://127.0.0.1:{port}/");
        let forwarded = format!("http://localhost.:{port}/");
        assert_eq!(
            client.get(direct).send().await.unwrap().status(),
            reqwest::StatusCode::FOUND
        );
        assert_eq!(
            client.get(&forwarded).send().await.unwrap().status(),
            reqwest::StatusCode::FORBIDDEN
        );
        fabric.set_proxy_loopback_allowed(true);
        assert_eq!(
            client.get(&forwarded).send().await.unwrap().status(),
            reqwest::StatusCode::FOUND
        );
        server.abort();
    }

    #[tokio::test]
    async fn same_port_tls_redirect_keeps_proxy_auth_outside_the_tunnel() {
        use chan_tls::{rustls, testing::pki};
        use std::io::{BufRead, BufReader, Write};

        fn read_headers(stream: impl std::io::Read) -> String {
            let mut head = Vec::new();
            let mut reader = BufReader::new(stream);
            while !head.ends_with(b"\r\n\r\n") {
                assert!(reader.read_until(b'\n', &mut head).unwrap() > 0);
                assert!(head.len() < MAX_RESPONSE_HEAD);
            }
            String::from_utf8(head).unwrap().to_ascii_lowercase()
        }

        let ca = pki::ca("test redirect CA");
        let leaf = pki::leaf(&ca);
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(chan_tls::default_provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![leaf.cert], leaf.key)
                .unwrap(),
        );
        let builder = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_der(&ca.cert).unwrap());
        let fabric = fabric().await;
        let client = client_builder_with_proxy(builder, fabric.proxy_client())
            .unwrap()
            .build()
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // The authority is identical on both hops. Only the second request
        // travels inside CONNECT and is invisible to the proxy.
        let request = client
            .get(format!("http://localhost.:{port}/start"))
            .bearer_auth("test")
            .header("cookie", "id=test")
            .header("x-chan-csrf", "test");
        let origin = async move {
            for tls in [false, true] {
                let (stream, _) = tokio::time::timeout(LONG_WAIT, listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let config = Arc::clone(&config);
                tokio::task::spawn_blocking(move || {
                    let mut socket = stream.into_std().unwrap();
                    socket.set_nonblocking(false).unwrap();
                    socket.set_read_timeout(Some(LONG_WAIT)).unwrap();
                    socket.set_write_timeout(Some(LONG_WAIT)).unwrap();
                    if tls {
                        let connection = rustls::ServerConnection::new(config).unwrap();
                        let mut stream = rustls::StreamOwned::new(connection, socket);
                        let head = read_headers(&mut stream);
                        assert!(head.starts_with("get /finish "));
                        for name in [
                            "proxy-authorization",
                            "authorization",
                            "cookie",
                            "x-chan-csrf",
                        ] {
                            assert!(!head.contains(&format!("\r\n{name}:")));
                        }
                        stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .unwrap();
                    } else {
                        let head = read_headers(&mut socket);
                        assert!(head.starts_with("get /start "));
                        assert!(!head.contains("\r\nproxy-authorization:"));
                        assert!(head.contains("\r\nauthorization: bearer test\r\n"));
                        write!(
                            socket,
                            "HTTP/1.1 302 Found\r\nLocation: https://localhost.:{port}/finish\r\n\
                             Content-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .unwrap();
                    }
                })
                .await
                .unwrap();
            }
        };
        let ((), reply) = tokio::join!(
            origin,
            crate::native_transfer::send_with_redirects(request, LONG_WAIT)
        );
        assert_eq!(reply.unwrap().status(), reqwest::StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn removal_keeps_protection_and_retires_an_existing_direct_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, observed_close) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            assert!(stream.read(&mut bytes).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            assert_eq!(stream.read(&mut bytes).await.unwrap(), 0);
            let _ = closed.send(());
            // A new dial would be a direct bypass, not a legitimate retry.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        });
        let fabric = fabric().await;
        let client = proxy_client(&fabric);
        let url = format!("http://localhost.:{}/sentinel", address.port());
        // Deliberate direct control proves the sentinel is reachable.
        assert_eq!(
            client.get(&url).send().await.unwrap().text().await.unwrap(),
            "ok"
        );
        let mut gateway = gateway();
        gateway.wireguard = Some("/missing/client.conf".into());
        gateway.wireguard_protection.networks = vec!["127.0.0.1/32".into()];
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled().await.unwrap();
        observed_close.await.unwrap();
        fabric.deny(&gateway.id).unwrap();
        fabric.settled().await.unwrap();
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unsupported_wireguard_preserves_public_non_ingress_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = manual(dir.path());
        let fabric = Fabric::bind().await.unwrap();
        fabric.set_capability(Err("WireGuard requires iOS 17".into()));
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled().await.unwrap();
        assert!(fabric
            .require_destination(&gateway.id, "https://tenant.private.example")
            .unwrap_err()
            .contains("iOS 17"));
        assert!(fabric
            .require_destination(&gateway.id, "https://tenant.public.example")
            .is_ok());
        assert!(fabric.view(&gateway.id).0.is_none());
    }

    #[tokio::test]
    async fn an_older_foreground_task_cannot_resume_after_another_background() {
        let fabric = fabric().await;
        fabric.suspend();
        let old = fabric.resume_ticket();
        fabric.suspend();
        assert!(!fabric.resume(old));
        let current = fabric.resume_ticket();
        assert_ne!(current & 1, 0);
        assert!(fabric.resume(current));
        assert_eq!(fabric.resume_ticket() & 1, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_retains_the_original_fence_through_later_publication() {
        let fabric = fabric().await;
        let original = CancellationToken::new();
        fabric
            .policy
            .lock()
            .unwrap()
            .retiring
            .push(("original".into(), original.clone()));
        assert!(fabric.settled().await.is_err());
        fabric.protect(&WireguardProtection::default()).unwrap();
        assert!(fabric.settled().await.is_err());
        original.cancel();
        fabric.settled().await.unwrap();
    }

    #[tokio::test]
    async fn native_guard_refuses_a_late_callback_after_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = manual(dir.path());
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(gateway.clone());
        store.lock().unwrap().save(&config).unwrap();
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = fabric().await;
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled().await.unwrap();
        assert!(state.gateway_manager.fabric.set(fabric).is_ok());
        let id = crate::gateway::synthesized_row_id(&gateway.id, "owner", "device");
        let guard = AccessGuard::new(
            &state,
            &id,
            &gateway.id,
            state.native_policy_generation(&id),
        )
        .unwrap()
        .unwrap();
        guard.check("https://tenant.private.example").unwrap();
        let old_epoch = guard.epoch().unwrap();
        let fabric = state.gateway_manager.fabric.get().unwrap();
        fabric.suspend();
        assert!(guard.check("https://tenant.private.example").is_err());
        let ticket = fabric.resume_ticket();
        assert!(fabric.resume(ticket));
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled_gateway(&gateway.id).await.unwrap();
        let recovered_epoch = guard.epoch().unwrap();
        guard
            .check_epoch("https://tenant.private.example", recovered_epoch)
            .unwrap();
        guard
            .check_epoch("https://tenant.private.example", recovered_epoch)
            .unwrap();
        guard.check("https://tenant.private.example").unwrap();
        assert!(guard
            .check_epoch("https://tenant.private.example", old_epoch)
            .is_err());
        guard
            .check_epoch("https://tenant.private.example", guard.epoch().unwrap())
            .unwrap();
        let origin = "https://tenant.private.example";
        let writer = guard.cookie_writer(origin).unwrap();
        let cookie = Arc::new(Mutex::new(String::new()));
        let old_cookie = Arc::clone(&cookie);
        // A timed-out caller leaves its submitted callback owning the writer.
        let cancelled = CancellationToken::new();
        let late_completion = move || {
            *old_cookie.lock().unwrap() = "old".into();
            drop(writer);
        };
        cancelled.cancel();
        state.invalidate_gateway_native(&gateway.id);
        assert!(guard.check(origin).unwrap_err().contains("superseded"));
        let successor = AccessGuard::new(
            &state,
            &id,
            &gateway.id,
            state.native_policy_generation(&id),
        )
        .unwrap()
        .unwrap();
        assert!(successor.cookie_writer(origin).is_err());
        assert!(state.cookie_writer(origin).is_err());
        late_completion();
        let successor_writer = successor.cookie_writer(origin).unwrap();
        *cookie.lock().unwrap() = "successor".into();
        assert_eq!(*cookie.lock().unwrap(), "successor");
        drop(successor_writer);
        let plain_writer = state.cookie_writer(origin).unwrap();
        assert!(successor.cookie_writer(origin).is_err());
        drop(plain_writer);
        assert!(successor.cookie_writer(origin).is_ok());
    }

    #[tokio::test]
    async fn plain_navigation_supersedes_a_queued_wireguard_return_home() {
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let origin = "https://tenant.private.example";
        let selected = Selected {
            id: "old".into(),
            origin: origin.into(),
            generation: state.native_policy_generation("old"),
            dispatch_id: None,
            committed_gen: Some(state.committed_gen()),
        };
        state.bump_native_policy_generation("old");
        assert!(selected.can_stop(&state));
        let app = tauri::test::mock_app();
        let window = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(origin.parse().unwrap()),
        )
        .build()
        .unwrap();
        let conn = crate::devserver::DevserverConn {
            https: true,
            host: "tenant.private.example".into(),
            port: 443,
            token: String::new(),
            name: "plain".into(),
            gateway: None,
        };
        state.devservers.set("plain".into(), conn.clone());
        navigate(
            app.handle(),
            &state,
            "plain",
            &conn,
            window,
            origin.parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert!(state.selected_wireguard_snapshot().is_none());
        assert!(!selected.can_stop(&state));
    }

    #[tokio::test]
    async fn wireguard_can_stop_survives_cancelled_async_leave_and_stops_on_policy_revoke() {
        use tauri::Manager;
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let fake = Arc::new(crate::platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let dir = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(library).await;
        assert!(state.embedded.set(embedded).is_ok());
        state
            .listeners_proved
            .store(true, std::sync::atomic::Ordering::Release);
        let home = crate::mobile_auth::mobile_launcher_url(&state).unwrap();

        let origin = "https://tenant.private.example";
        let page: url::Url = format!("{origin}/notes?w=w-1").parse().unwrap();
        state.devservers.set(
            "gw:wg".into(),
            crate::devserver::direct_conn(origin, "tok").unwrap(),
        );
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = crate::runtime_capability::tests::window_at(&app, "main", page.as_str());

        let policy_gen = state.native_policy_generation("gw:wg");
        let _staged = crate::close_preflight::stage_pending_navigation_core(
            &state,
            page.clone(),
            crate::state::NavigationClaim::Force,
            crate::state::StagedNavigationMeta {
                target_selected_wireguard: Some(crate::state::StagedWireguardSelection {
                    id: "gw:wg".into(),
                    origin: origin.into(),
                    generation: policy_gen,
                }),
                target_last_remote_origin: Some((origin.into(), "gw:wg".into())),
                ..Default::default()
            },
        )
        .unwrap();
        let committed = crate::close_preflight::apply_commit_navigation_core(&state, &page, None);
        assert!(committed.committed && !committed.off_list);
        let gen_after_commit = state.committed_gen();
        let epoch_after_commit = state.navigation_epoch();

        // Simulate an async leave that bumped navigation_epoch and then
        // stayed on the page without replacing committed_gen.
        let _leave_ticket = state.claim_async_leave_ticket();
        assert_eq!(state.committed_gen(), gen_after_commit);
        assert_eq!(state.navigation_epoch(), epoch_after_commit + 1);

        let selected_snapshot = state
            .selected_wireguard_snapshot()
            .expect("WireGuard selection stays attached to committed page");
        state.bump_native_policy_generation("gw:wg");
        state.devservers.remove("gw:wg");

        // Verify stop_selected removes the selection, passes can_stop despite
        // the bumped navigation_epoch, stops the WebView load, and goes home.
        stop_selected(app.handle(), &state, "gw:wg");
        assert!(
            selected_snapshot.committed_gen == Some(gen_after_commit),
            "promoted selection must bind to committed_gen"
        );
        assert!(
            fake.calls.lock().unwrap().iter().any(|c| c == "stop:main"),
            "revoked WireGuard page must invoke stop:main after cancelled async leave"
        );
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(state.committed_url(), Some(home));
    }

    #[tokio::test]
    async fn registry_save_failure_preserves_the_live_policy_and_saved_protection() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = manual(dir.path());
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&config_dir).unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            config_dir.join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());
        let registry = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        );
        let row = registry
            .add(chan_server::GatewayInput {
                url: gateway.url.clone(),
                label: None,
                wireguard: Some(gateway.wireguard.unwrap().display().to_string()),
            })
            .unwrap();
        fabric.settled().await.unwrap();
        let saved = store.lock().unwrap().get().unwrap();
        assert_eq!(
            saved.gateways[0].wireguard_protection.networks,
            ["10.7.0.0/24"]
        );
        let before = fabric.view(&row.id).0;
        store.lock().unwrap().fail_save_for_test(false, 0);
        let refused = registry.remove(&row.id);
        assert!(refused.is_err());
        assert_eq!(fabric.view(&row.id).0, before);
        assert_eq!(
            store.lock().unwrap().get().unwrap().gateways,
            saved.gateways
        );
        assert!(registry.remove(&row.id).unwrap());
        assert!(fabric.view(&row.id).0.is_none());
        assert!(fabric
            .policy
            .lock()
            .unwrap()
            .retained
            .networks
            .contains(&"10.7.0.0/24".into()));
    }

    #[test]
    fn missing_key_retains_only_validated_enrolled_ingress_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let mut gateway = gateway();
        gateway.wireguard_public_key = Some("key".into());
        gateway.wireguard_enrolled_key = Some("key".into());
        gateway.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: dir.path().join("missing.key"),
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.0/24".into()],
            persistent_keepalive: Some(25),
            ingresses: vec![crate::config::WireguardIngress {
                id: "private".into(),
                endpoint: "127.0.0.1:9".into(),
                public_key: base64::engine::general_purpose::STANDARD.encode([2u8; 32]),
                hosts: vec![crate::config::WireguardHost {
                    name: "*.private.example".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = prepare(&gateway);
        assert!(prepared.configs.is_err());
        assert_eq!(prepared.protection.hosts, ["*.private.example"]);
        assert_eq!(prepared.protection.networks, ["10.7.0.0/24"]);
        assert!(!host_matches(
            &prepared.protection.hosts[0],
            "tenant.public.example"
        ));
    }

    #[tokio::test]
    async fn invalid_candidate_cannot_poison_later_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let mut gateway = manual(dir.path());
        let fabric = fabric().await;
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled().await.unwrap();
        let original = fabric.policy.lock().unwrap().retained.clone();
        let original_status = fabric.view(&gateway.id).0;
        gateway.wireguard_hosts[0].name = "127.0.0.1".into();
        assert!(prepare(&gateway).validate().is_err());
        assert!(fabric.reconcile(&gateway, prepare(&gateway)).is_err());
        assert_eq!(fabric.policy.lock().unwrap().retained, original);
        assert_eq!(fabric.view(&gateway.id).0, original_status);
        fabric.deny(&gateway.id).unwrap();
        fabric.settled().await.unwrap();
        assert!(fabric.view(&gateway.id).0.is_none());
        assert!(host_matches("*.PRIVATE.Example", "tenant.private.example"));
    }

    #[tokio::test]
    async fn a_parked_gateway_does_not_block_a_healthy_cached_connection() {
        let dir = tempfile::tempdir().unwrap();
        let first = manual(dir.path());
        let mut second = first.clone();
        second.id = "gw-87654321".into();
        second.wireguard_hosts[0].name = "*.second.example".into();
        let fabric = fabric().await;
        fabric.reconcile(&first, prepare(&first)).unwrap();
        fabric.reconcile(&second, prepare(&second)).unwrap();
        fabric.settled().await.unwrap();
        fabric.suspend();
        let ticket = fabric.resume_ticket();
        let pending = CancellationToken::new();
        fabric
            .policy
            .lock()
            .unwrap()
            .retiring
            .push((first.id.clone(), pending.clone()));
        fabric.settled_gateway(&second.id).await.unwrap();
        assert!(fabric.resume(ticket));
        fabric.reconcile(&second, prepare(&second)).unwrap();
        fabric.settled_gateway(&second.id).await.unwrap();
        assert!(fabric
            .require_destination(&second.id, "https://tenant.second.example")
            .is_ok());
        assert!(fabric
            .require_destination(&first.id, "https://tenant.private.example")
            .is_err());
        pending.cancel();
    }

    #[tokio::test]
    async fn discovery_add_remove_and_peer_rotation_preserve_protection_and_healthy_ingress() {
        let dir = tempfile::tempdir().unwrap();
        let mut gateway = gateway();
        let generated = crate::wireguard_keys::generate(dir.path(), &gateway.id).unwrap();
        gateway.wireguard_public_key = Some(generated.public_key.clone());
        gateway.wireguard_enrolled_key = Some(generated.public_key);
        gateway.wireguard_key_file = Some(generated.path.clone());
        let ingress = |id: &str, key: u8, port: u16| crate::config::WireguardIngress {
            id: id.into(),
            endpoint: format!("127.0.0.1:{port}"),
            public_key: base64::engine::general_purpose::STANDARD.encode([key; 32]),
            hosts: vec![crate::config::WireguardHost {
                name: format!("*.{id}.example"),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }],
        };
        gateway.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: generated.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.0/24".into()],
            persistent_keepalive: None,
            ingresses: vec![ingress("first", 2, 9)],
        });
        let fabric = fabric().await;
        let prepared = prepare(&gateway);
        gateway.wireguard_protection = prepared.protection.clone();
        fabric.reconcile(&gateway, prepared).unwrap();
        fabric.settled().await.unwrap();
        let first_fingerprint =
            fabric.policy.lock().unwrap().rows[&gateway.id].routes[0].fingerprint;
        let mut discovery = crate::devserver::GatewayDiscovery {
            kind: "chan-gateway".into(),
            api_version: 1,
            identity_origin: gateway.url.clone(),
            mobile_authorize_url: format!("{}/mobile/authorize", gateway.url),
            mobile_entry_url: format!("{}/mobile/entry", gateway.url),
            mobile_roster_url: format!("{}/mobile/roster", gateway.url),
            devserver_proxy_origin: "https://proxy.example".into(),
            devserver_proxy_host_depth: 2,
            wireguard: Some(crate::devserver::WireguardDiscovery {
                mobile_enrollment: false,
                endpoint: "127.0.0.1:9".into(),
                public_key: ingress("first", 2, 9).public_key,
                allowed_ips: Some(vec!["10.7.0.0/24".into()]),
                persistent_keepalive: None,
                ingresses: Some(vec![ingress("first", 2, 9), ingress("second", 3, 10)]),
            }),
        };
        assert!(reconcile_discovery(&mut gateway, &discovery).unwrap());
        let prepared = prepare(&gateway);
        prepared.validate().unwrap();
        gateway.wireguard_protection = prepared.protection.clone();
        fabric.reconcile(&gateway, prepared).unwrap();
        fabric.settled().await.unwrap();
        let before = fabric.policy.lock().unwrap().rows[&gateway.id]
            .routes
            .iter()
            .map(|route| (route.id.clone(), route.fingerprint))
            .collect::<Vec<_>>();
        assert_eq!(before[0].1, first_fingerprint);
        assert_eq!(before.len(), 2);
        assert!(gateway
            .wireguard_protection
            .hosts
            .contains(&"*.second.example".into()));
        let entry = discovery.wireguard.as_mut().unwrap();
        let next = ingress("second", 4, 11);
        entry.endpoint = next.endpoint.clone();
        entry.public_key = next.public_key.clone();
        entry.ingresses = Some(vec![next]);
        assert!(reconcile_discovery(&mut gateway, &discovery).unwrap());
        let prepared = prepare(&gateway);
        gateway.wireguard_protection = prepared.protection.clone();
        fabric.reconcile(&gateway, prepared).unwrap();
        fabric.settled().await.unwrap();
        let policy = fabric.policy.lock().unwrap();
        assert_eq!(policy.rows[&gateway.id].routes.len(), 1);
        assert_ne!(policy.rows[&gateway.id].routes[0].fingerprint, before[1].1);
        assert!(policy.retained.hosts.contains(&"*.first.example".into()));
        drop(policy);
        assert!(fabric
            .require_destination(&gateway.id, "https://tenant.first.example")
            .is_err());
        assert!(fabric
            .require_destination(&gateway.id, "https://tenant.second.example")
            .is_ok());
        let mut manual = manual(dir.path());
        assert!(!reconcile_discovery(&mut manual, &discovery).unwrap());
    }

    #[tokio::test]
    async fn protected_literal_ipv6_and_mapped_aliases_refuse_without_webview_capability() {
        for (network, target) in [
            ("fd77::/64", "https://[fd77::1]"),
            ("10.7.0.0/24", "https://[::ffff:10.7.0.1]"),
            ("::ffff:10.7.0.0/120", "https://10.7.0.1"),
        ] {
            let mut gateway = gateway();
            gateway.wireguard = Some("/missing/client.conf".into());
            gateway.wireguard_protection.networks = vec![network.into()];
            let fabric = Fabric::bind().await.unwrap();
            fabric.set_capability(Err("WireGuard requires iOS 17".into()));
            fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
            fabric.settled().await.unwrap();
            assert!(fabric
                .require_destination(&gateway.id, target)
                .unwrap_err()
                .contains("iOS 17"));
        }
        let networks = crate::wireguard_keys::cidrs(&["::/0".into()]).unwrap();
        assert!(!protected_address(
            &networks[0],
            "127.0.0.1".parse().unwrap()
        ));
    }

    fn generate_secret() -> (chan_wireguard::x25519::StaticSecret, String) {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).unwrap();
        let secret = chan_wireguard::x25519::StaticSecret::from(bytes);
        let public = base64::engine::general_purpose::STANDARD
            .encode(chan_wireguard::x25519::PublicKey::from(&secret).as_bytes());
        (secret, public)
    }

    struct LoopbackPeer {
        _tunnel: Tunnel,
        endpoint: String,
        public_key: String,
        http_port: u16,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for LoopbackPeer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn start_loopback_peer(client_public_key: &str, body: &'static str) -> LoopbackPeer {
        let (peer_secret, peer_public) = generate_secret();
        let client_pub = parse_public_key(client_public_key).unwrap();
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_addr = udp.local_addr().unwrap();
        let placeholder: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let config = chan_wireguard::config::Config {
            private_key: peer_secret,
            addresses: vec![chan_wireguard::config::Cidr {
                addr: "10.7.0.1".parse().unwrap(),
                prefix: 32,
            }],
            mtu: None,
            peer: chan_wireguard::config::Peer {
                public_key: client_pub,
                preshared_key: None,
                endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                allowed_ips: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.2".parse().unwrap(),
                    prefix: 32,
                }],
                persistent_keepalive: None,
            },
        };
        let tunnel = Tunnel::start_on(config, udp, placeholder).unwrap();
        let mut listener = tunnel.listen(0).unwrap();
        let http_port = listener.port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let task_hits = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            loop {
                let Ok(mut stream) = listener.accept().await else {
                    break;
                };
                let conn_hits = Arc::clone(&task_hits);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                    conn_hits.fetch_add(1, Ordering::Relaxed);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        LoopbackPeer {
            _tunnel: tunnel,
            endpoint: udp_addr.to_string(),
            public_key: peer_public,
            http_port,
            hits,
            task,
        }
    }

    fn proxy_client(fabric: &Fabric) -> reqwest::Client {
        client_builder_with_proxy(reqwest::Client::builder(), fabric.proxy_client())
            .unwrap()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }

    fn enrolled_gateway_with_peers(
        id: &str,
        key: &crate::wireguard_keys::GeneratedKey,
        peers: &[(&str, &LoopbackPeer)],
    ) -> Gateway {
        let mut gw = gateway();
        gw.id = id.into();
        gw.wireguard_public_key = Some(key.public_key.clone());
        gw.wireguard_enrolled_key = Some(key.public_key.clone());
        gw.wireguard_key_file = Some(key.path.clone());
        let ingresses = peers
            .iter()
            .map(|(ingress_id, peer)| crate::config::WireguardIngress {
                id: (*ingress_id).into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![crate::config::WireguardHost {
                    name: format!("*.{ingress_id}.example.test"),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            })
            .collect();
        gw.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: key.path.clone(),
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses,
        });
        let prepared = prepare(&gw);
        gw.wireguard_protection = prepared.protection;
        gw
    }

    #[tokio::test]
    async fn reconcile_replaces_a_tunnel_whose_driver_stopped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (client_secret, client_public) = generate_secret();
        let peer = start_loopback_peer(&client_public, "ok").await;

        let conf = dir.path().join("client.conf");
        std::fs::write(
            &conf,
            format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {}\nEndpoint = {}\nAllowedIPs = 10.7.0.1/32\n",
                base64::engine::general_purpose::STANDARD.encode(client_secret.to_bytes()),
                peer.public_key,
                peer.endpoint
            ),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut gw = gateway();
        gw.wireguard = Some(conf);
        gw.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.private.example.test".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        let client = proxy_client(&fabric);
        let url = format!(
            "http://tenant.private.example.test:{}/probe",
            peer.http_port
        );
        assert_eq!(
            client.get(&url).send().await.unwrap().text().await.unwrap(),
            "ok"
        );
        assert_eq!(fabric.view(&gw.id).0.as_deref(), Some("connected"));
        let before = fabric.ingress_instances(&gw.id);

        fabric.mark_closed_for_test(&gw.id, &gw.id);
        let (status, ingresses, _) = fabric.view(&gw.id);
        assert_eq!(status.as_deref(), Some(STOPPED));
        assert_eq!(ingresses[0].status, STOPPED);
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::RestartOnly
        );
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.private.example.test")
            .unwrap_err()
            .contains(STOPPED));

        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        assert_ne!(fabric.ingress_instances(&gw.id), before);
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::None
        );
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.private.example.test")
            .is_ok());
        assert_eq!(
            client.get(&url).send().await.unwrap().text().await.unwrap(),
            "ok"
        );
        assert_eq!(fabric.view(&gw.id).0.as_deref(), Some("connected"));
    }

    #[tokio::test]
    async fn route_change_distinguishes_restart_only_from_policy_changes() {
        let dir = tempfile::tempdir().unwrap();
        let client_key = crate::wireguard_keys::generate(dir.path(), "gw-rc").unwrap();
        let peer = start_loopback_peer(&client_key.public_key, "ok").await;
        let gw = enrolled_gateway_with_peers("gw-rc", &client_key, &[("p1", &peer)]);

        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        // Identical config with all tunnels open -> None.
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::None
        );

        // Mark tunnel closed: identical config -> RestartOnly.
        fabric.mark_closed_for_test(&gw.id, "gw-rc/p1");
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::RestartOnly
        );

        // Closed tunnel + peer key changed -> PolicyChanged.
        let mut peer_key_changed = gw.clone();
        let (_, other_pub) = generate_secret();
        peer_key_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses[0]
            .public_key = other_pub;
        assert!(
            prepare(&peer_key_changed).configs.is_ok(),
            "peer_key_changed must reach the route compare"
        );
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&peer_key_changed), true),
            RouteChange::PolicyChanged
        );

        // Closed tunnel + endpoint changed -> PolicyChanged.
        let mut endpoint_changed = gw.clone();
        endpoint_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses[0]
            .endpoint = "127.0.0.1:9".into();
        assert!(
            prepare(&endpoint_changed).configs.is_ok(),
            "endpoint_changed must reach the route compare"
        );
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&endpoint_changed), true),
            RouteChange::PolicyChanged
        );

        // Closed tunnel + host changed -> PolicyChanged.
        let mut host_changed = gw.clone();
        host_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses[0]
            .hosts[0]
            .name = "*.other.example.test".into();
        assert!(
            prepare(&host_changed).configs.is_ok(),
            "host_changed must reach the route compare"
        );
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&host_changed), true),
            RouteChange::PolicyChanged
        );

        // Closed tunnel + ingress id changed -> PolicyChanged.
        let mut id_changed = gw.clone();
        id_changed.wireguard_enrollment.as_mut().unwrap().ingresses[0].id = "p2".into();
        assert!(
            prepare(&id_changed).configs.is_ok(),
            "id_changed must reach the route compare"
        );
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&id_changed), true),
            RouteChange::PolicyChanged
        );

        // Closed tunnel + ingress count changed -> PolicyChanged.
        let mut count_changed = gw.clone();
        let mut second = count_changed
            .wireguard_enrollment
            .as_ref()
            .unwrap()
            .ingresses[0]
            .clone();
        second.id = "p2".into();
        second.hosts[0].name = "*.p2.example.test".into();
        count_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses
            .push(second);
        assert!(
            prepare(&count_changed).configs.is_ok(),
            "count_changed must reach the route compare"
        );
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&count_changed), true),
            RouteChange::PolicyChanged
        );

        // Gateway disabled while it still has routes -> PolicyChanged.
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), false),
            RouteChange::PolicyChanged
        );

        // Unknown gateway id -> PolicyChanged.
        assert_eq!(
            fabric.route_change("gw-unknown", &prepare(&gw), true),
            RouteChange::PolicyChanged
        );
    }

    /// A gateway whose one ingress is the silent peer at 127.0.0.1:9.
    async fn silent_gateway(fabric: &Fabric, dir: &std::path::Path) -> Gateway {
        let gw = manual(dir);
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        gw
    }

    /// Hold the stand-in refresh until the returned gate closes.
    fn hold_refreshes(fabric: &Fabric) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *fabric.refresh_gate.lock().unwrap() = Arc::clone(&gate);
        gate
    }

    async fn wait_until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    const LONG_WAIT: Duration = Duration::from_secs(10);

    fn spawn_refresh(
        fabric: &Arc<Fabric>,
        id: &str,
    ) -> tokio::task::JoinHandle<Result<(), RefreshError>> {
        let fabric = Arc::clone(fabric);
        let id = id.to_string();
        tokio::spawn(async move { fabric.refresh_gateway(&id, LONG_WAIT).await })
    }

    fn calls(fabric: &Fabric) -> u64 {
        fabric.refresh_calls.load(Ordering::Acquire)
    }

    #[tokio::test]
    async fn concurrent_refreshes_of_a_gateway_share_one_tunnel_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        let gate = hold_refreshes(&fabric);
        let first = spawn_refresh(&fabric, &gw.id);
        let second = spawn_refresh(&fabric, &gw.id);
        wait_until("both refreshes joined", || {
            fabric.refresh_attempts.load(Ordering::Acquire) == 2
        })
        .await;
        assert_eq!(calls(&fabric), 1);
        gate.close();
        assert_eq!(first.await.unwrap(), Ok(()));
        assert_eq!(second.await.unwrap(), Ok(()));
        assert_eq!(calls(&fabric), 1);
    }

    #[tokio::test]
    async fn a_refresh_outlives_a_waiter_that_gives_up() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        let gate = hold_refreshes(&fabric);
        assert_eq!(
            fabric
                .refresh_gateway(&gw.id, Duration::from_millis(50))
                .await,
            Err(RefreshError::TimedOut)
        );
        assert_eq!(calls(&fabric), 1);

        // Every retry reconciles first; the kept ingress keeps its refresh.
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        let retry = spawn_refresh(&fabric, &gw.id);
        wait_until("the retry joined", || {
            fabric.refresh_attempts.load(Ordering::Acquire) == 2
        })
        .await;
        assert_eq!(calls(&fabric), 1);
        gate.close();
        assert_eq!(retry.await.unwrap(), Ok(()));
        assert_eq!(calls(&fabric), 1);

        // The gateway's refresh succeeded: the next recovery refreshes again.
        assert_eq!(fabric.refresh_gateway(&gw.id, LONG_WAIT).await, Ok(()));
        assert_eq!(calls(&fabric), 2);
    }

    #[tokio::test]
    async fn an_answer_no_one_waited_for_is_kept_for_the_next_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        let gate = hold_refreshes(&fabric);
        assert!(fabric
            .refresh_gateway(&gw.id, Duration::from_millis(50))
            .await
            .is_err());
        let answered = fabric.refresh_answered(&gw.id);
        gate.close();
        tokio::time::timeout(Duration::from_secs(5), answered)
            .await
            .expect("the refresh in flight reports its end");

        assert_eq!(
            fabric
                .refresh_gateway(&gw.id, Duration::from_millis(50))
                .await,
            Ok(())
        );
        assert_eq!(calls(&fabric), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), fabric.refresh_answered(&gw.id))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_background_drops_the_refresh_in_flight_and_refuses_another() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        let gate = hold_refreshes(&fabric);
        let waiting = spawn_refresh(&fabric, &gw.id);
        wait_until("the refresh started", || calls(&fabric) == 1).await;
        fabric.suspend();
        let stopped = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("a background stops the refresh's waiter")
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(stopped.contains("tunnel refresh stopped"), "{stopped}");

        let refused = fabric
            .refresh_gateway(&gw.id, LONG_WAIT)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("background"), "{refused}");
        assert_eq!(calls(&fabric), 1);

        assert!(fabric.resume(fabric.resume_ticket()));
        let parked = fabric
            .refresh_gateway(&gw.id, LONG_WAIT)
            .await
            .unwrap_err()
            .to_string();
        assert!(parked.contains("foreground recovery"), "{parked}");
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        let next = spawn_refresh(&fabric, &gw.id);
        wait_until("the next foreground refreshes again", || {
            calls(&fabric) == 2
        })
        .await;
        gate.close();
        assert_eq!(next.await.unwrap(), Ok(()));
    }

    /// The phone's refresh is the tunnel's own: it answers once the peer
    /// does, and keeps waiting while the peer is silent.
    #[tokio::test]
    async fn the_gateway_refresh_waits_for_the_peer_to_answer() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (client_secret, client_public) = generate_secret();
        let peer = start_loopback_peer(&client_public, "ok").await;
        let conf = dir.path().join("live.conf");
        std::fs::write(
            &conf,
            format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {}\nEndpoint = {}\nAllowedIPs = 10.7.0.1/32\n",
                base64::engine::general_purpose::STANDARD.encode(client_secret.to_bytes()),
                peer.public_key,
                peer.endpoint
            ),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut live = gateway();
        live.wireguard = Some(conf);
        live.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.private.example.test".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        let answered = fabric().await;
        answered.real_refresh.store(true, Ordering::Release);
        answered.reconcile(&live, prepare(&live)).unwrap();
        answered.settled().await.unwrap();
        assert_eq!(answered.refresh_gateway(&live.id, LONG_WAIT).await, Ok(()));

        let silent = fabric().await;
        silent.real_refresh.store(true, Ordering::Release);
        let gw = silent_gateway(&silent, dir.path()).await;
        assert_eq!(
            silent.refresh_gateway(&gw.id, Duration::from_secs(1)).await,
            Err(RefreshError::TimedOut)
        );
        assert_eq!(calls(&answered), 1);
        assert_eq!(calls(&silent), 1);
    }

    /// With several ingresses, the gateway's refresh succeeds once its wait
    /// ends with one answered and none failed. The silent ingress keeps its
    /// refresh for the next call to join; the answered one refreshes again.
    #[tokio::test]
    async fn a_silent_ingress_does_not_hold_back_its_answered_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::wireguard_keys::generate(dir.path(), "gw-two").unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let p2 = start_loopback_peer(&key.public_key, "p2").await;
        let gw = enrolled_gateway_with_peers("gw-two", &key, &[("p1", &p1), ("p2", &p2)]);
        drop(p2);
        let fabric = fabric().await;
        fabric.real_refresh.store(true, Ordering::Release);
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let short = Duration::from_millis(50);

        // The live ingress answers within the handshake floor; each short
        // wait until then joins the same two refreshes.
        tokio::time::timeout(LONG_WAIT, async {
            while let Err(error) = fabric.refresh_gateway(&gw.id, short).await {
                assert_eq!(error, RefreshError::TimedOut);
            }
        })
        .await
        .expect("the gateway is ready once its live ingress answers");
        assert_eq!(calls(&fabric), 2);

        // The answer was used: the live ingress refreshes again, the silent
        // one is still on its first refresh.
        let _ = fabric.refresh_gateway(&gw.id, short).await;
        assert_eq!(calls(&fabric), 3);
    }

    /// A failed refresh is no answer: a retry keeps its backoff, and the
    /// next attempt starts that refresh again.
    #[tokio::test]
    async fn a_failed_refresh_is_not_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        fabric.refresh_fails.store(true, Ordering::Release);
        let failed = fabric
            .refresh_gateway(&gw.id, LONG_WAIT)
            .await
            .unwrap_err()
            .to_string();
        assert!(failed.contains("test tunnel refresh failed"), "{failed}");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), fabric.refresh_answered(&gw.id))
                .await
                .is_err()
        );
        assert_eq!(calls(&fabric), 1);
        fabric.refresh_fails.store(false, Ordering::Release);
        assert_eq!(fabric.refresh_gateway(&gw.id, LONG_WAIT).await, Ok(()));
        assert_eq!(calls(&fabric), 2);
    }

    /// Answer the ingress's refresh at once, as its peer would.
    fn answer_now(fabric: &Fabric, gateway: &str, ingress: &str) {
        let result = futures::future::ready(Ok(())).boxed().shared();
        let mut policy = fabric.policy.lock().unwrap();
        let route = policy
            .rows
            .get_mut(gateway)
            .unwrap()
            .routes
            .iter_mut()
            .find(|route| route.id == ingress)
            .unwrap();
        let (refresh_id, partial_deadline, active_claims, retry_claims) =
            if let Some(old) = route.refresh.take() {
                old.task.abort();
                (
                    old.refresh_id,
                    old.partial_deadline,
                    old.active_claims,
                    old.retry_claims,
                )
            } else {
                (
                    next_refresh_id(),
                    tokio::time::Instant::now(),
                    BTreeMap::new(),
                    BTreeSet::new(),
                )
            };
        route.refresh = Some(InflightRefresh {
            refresh_id,
            result,
            task: tokio::spawn(async {}).abort_handle(),
            partial_deadline,
            active_claims,
            retry_claims,
        });
    }

    /// A gateway of two ingresses whose refresh just succeeded with p1
    /// answered and p2's refresh still held.
    async fn partly_ready(
        id: &'static str,
        dir: &std::path::Path,
    ) -> (
        Arc<Fabric>,
        Gateway,
        Arc<tokio::sync::Semaphore>,
        [LoopbackPeer; 2],
    ) {
        let key = crate::wireguard_keys::generate(dir, id).unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let p2 = start_loopback_peer(&key.public_key, "p2").await;
        let gw = enrolled_gateway_with_peers(id, &key, &[("p1", &p1), ("p2", &p2)]);
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let gate = hold_refreshes(&fabric);
        let short = Duration::from_millis(50);
        assert_eq!(
            fabric.refresh_gateway(&gw.id, short).await,
            Err(RefreshError::TimedOut)
        );
        answer_now(&fabric, &gw.id, &format!("{id}/p1"));
        assert_eq!(fabric.refresh_gateway(&gw.id, short).await, Ok(()));
        assert_eq!(calls(&fabric), 2);
        (fabric, gw, gate, [p1, p2])
    }

    /// After a ready with one ingress silent, that ingress's later answer
    /// belongs to no recovery: the next one refreshes both ingresses.
    #[tokio::test]
    async fn an_answer_after_a_partial_ready_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (fabric, gw, gate, _peers) = partly_ready("gw-late", dir.path()).await;
        let answered =
            || tokio::time::timeout(Duration::from_millis(50), fabric.refresh_answered(&gw.id));
        assert!(answered().await.is_err());
        gate.close();
        wait_until("the superseded refresh ends", || {
            fabric.policy.lock().unwrap().rows[&gw.id].routes[1]
                .refresh
                .as_ref()
                .is_some_and(|refresh| refresh.answer().is_some())
        })
        .await;
        assert!(answered().await.is_err());
        assert_eq!(fabric.refresh_gateway(&gw.id, LONG_WAIT).await, Ok(()));
        assert_eq!(calls(&fabric), 4);
    }

    /// A recovery that joins a superseded refresh while it runs claims it:
    /// its answer then serves the recovery's next attempt.
    #[tokio::test]
    async fn a_recovery_that_joins_a_superseded_refresh_keeps_its_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (fabric, gw, gate, _peers) = partly_ready("gw-claim", dir.path()).await;
        let short = Duration::from_millis(50);
        assert_eq!(
            fabric.refresh_gateway(&gw.id, short).await,
            Err(RefreshError::TimedOut)
        );
        assert_eq!(calls(&fabric), 3);
        gate.close();
        tokio::time::timeout(Duration::from_secs(5), fabric.refresh_answered(&gw.id))
            .await
            .expect("both refreshes answer");
        assert_eq!(fabric.refresh_gateway(&gw.id, short).await, Ok(()));
        assert_eq!(calls(&fabric), 3);
    }

    #[tokio::test]
    async fn enrolled_reconcile_restarts_only_the_ingress_whose_driver_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::wireguard_keys::generate(dir.path(), "gw-multi").unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let p2 = start_loopback_peer(&key.public_key, "p2").await;
        let gw = enrolled_gateway_with_peers("gw-multi", &key, &[("p1", &p1), ("p2", &p2)]);

        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let instances =
            || -> BTreeMap<String, u64> { fabric.ingress_instances(&gw.id).into_iter().collect() };
        let initial = instances();

        // While p1 is still "connecting", marking p2 closed must give STOPPED precedence.
        fabric.mark_closed_for_test(&gw.id, "gw-multi/p2");
        let (summary, ingresses, _) = fabric.view(&gw.id);
        assert_eq!(ingresses[0].status, "connecting");
        assert_eq!(ingresses[1].status, STOPPED);
        assert_eq!(summary.as_deref(), Some(STOPPED));
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::RestartOnly
        );

        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let after_p2 = instances();
        assert_eq!(after_p2["gw-multi/p1"], initial["gw-multi/p1"]);
        assert_ne!(after_p2["gw-multi/p2"], initial["gw-multi/p2"]);

        let client = proxy_client(&fabric);
        let u1 = format!("http://tenant.p1.example.test:{}/probe", p1.http_port);
        let u2 = format!("http://tenant.p2.example.test:{}/probe", p2.http_port);
        assert_eq!(
            client.get(&u1).send().await.unwrap().text().await.unwrap(),
            "p1"
        );
        assert_eq!(
            client.get(&u2).send().await.unwrap().text().await.unwrap(),
            "p2"
        );

        // Now mark p1 closed while p2 stays live and connected.
        fabric.mark_closed_for_test(&gw.id, "gw-multi/p1");
        let (summary, ingresses, _) = fabric.view(&gw.id);
        assert_eq!(ingresses[0].status, STOPPED);
        assert_eq!(ingresses[1].status, "connected");
        assert_eq!(summary.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p1.example.test")
            .unwrap_err()
            .contains(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p2.example.test")
            .is_ok());

        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let after_p1 = instances();
        assert_ne!(after_p1["gw-multi/p1"], after_p2["gw-multi/p1"]);
        assert_eq!(after_p1["gw-multi/p2"], after_p2["gw-multi/p2"]);
        assert_eq!(
            client.get(&u1).send().await.unwrap().text().await.unwrap(),
            "p1"
        );
        assert_eq!(
            client.get(&u2).send().await.unwrap().text().await.unwrap(),
            "p2"
        );
    }

    #[tokio::test]
    async fn real_tunnel_shutdown_and_reconcile_saved_resume_recovery() {
        use tauri::{Listener, Manager};
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let wg_dir = store.lock().unwrap().wireguard_dir();
        let key = crate::wireguard_keys::generate(&wg_dir, "gw-resume").unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let p2 = start_loopback_peer(&key.public_key, "p2").await;
        let gw = enrolled_gateway_with_peers("gw-resume", &key, &[("p1", &p1), ("p2", &p2)]);
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw.clone());
            guard.save(&cfg).unwrap();
        }

        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(crate::serve::SERVES_CHANGED, move |_| {
            let _ = signal_tx.send(());
        });
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id, change| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                invalidate_native(&app_for_invalidate, &state, id, change);
            }));

        reconcile_saved(&state, &gw.id).unwrap();
        fabric.settled_gateway(&gw.id).await.unwrap();

        let client = proxy_client(&fabric);
        let u1 = format!("http://tenant.p1.example.test:{}/probe", p1.http_port);
        let u2 = format!("http://tenant.p2.example.test:{}/probe", p2.http_port);
        assert_eq!(
            client.get(&u1).send().await.unwrap().text().await.unwrap(),
            "p1"
        );
        assert_eq!(
            client.get(&u2).send().await.unwrap().text().await.unwrap(),
            "p2"
        );

        let synth_id = crate::gateway::synthesized_row_id(&gw.id, "alice", &"d".repeat(64));
        let gen_before = state.native_policy_generation(&synth_id);
        state.devservers.set(
            synth_id.clone(),
            crate::devserver::DevserverConn {
                https: false,
                host: "tenant.p1.example.test".into(),
                port: 443,
                token: String::new(),
                name: "alice".into(),
                gateway: None,
            },
        );
        assert!(state.devservers.is_connected(&synth_id));
        let before: BTreeMap<String, u64> = fabric.ingress_instances(&gw.id).into_iter().collect();

        // Trigger a real Tunnel::shut_down() on p1 via scratch ConnectProxy retirement.
        fabric
            .shut_down_ingress_for_test(&gw.id, "gw-resume/p1")
            .await;
        let (summary, ingresses, _) = fabric.view(&gw.id);
        assert_eq!(ingresses[0].status, STOPPED);
        assert_eq!(summary.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p1.example.test")
            .unwrap_err()
            .contains(STOPPED));
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::RestartOnly
        );

        // Execute the exact mobile_auth::resume_wireguard foreground call sequence.
        fabric.suspend();
        let ticket = fabric.resume_ticket();
        fabric.settled_gateway(&gw.id).await.unwrap();
        while signal_rx.try_recv().is_ok() {}
        assert!(fabric.resume(ticket));
        reconcile_saved(&state, &gw.id).unwrap();
        fabric.settled_gateway(&gw.id).await.unwrap();

        assert!(!state.devservers.is_connected(&synth_id));
        assert!(state.native_policy_generation(&synth_id) > gen_before);
        assert!(signal_rx.try_recv().is_ok());

        let after: BTreeMap<String, u64> = fabric.ingress_instances(&gw.id).into_iter().collect();
        assert_ne!(after["gw-resume/p1"], before["gw-resume/p1"]);
        assert_eq!(after["gw-resume/p2"], before["gw-resume/p2"]);
        assert_ne!(fabric.view(&gw.id).0.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p1.example.test")
            .is_ok());
        assert_eq!(
            client.get(&u1).send().await.unwrap().text().await.unwrap(),
            "p1"
        );
        assert_eq!(
            client.get(&u2).send().await.unwrap().text().await.unwrap(),
            "p2"
        );
    }

    #[tokio::test]
    async fn reconcile_saved_recovery_with_no_connected_devservers_refreshes_launcher() {
        use tauri::{Listener, Manager};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let wg_dir = store.lock().unwrap().wireguard_dir();
        let key = crate::wireguard_keys::generate(&wg_dir, "gw-no-ds").unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let gw = enrolled_gateway_with_peers("gw-no-ds", &key, &[("p1", &p1)]);
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw.clone());
            guard.save(&cfg).unwrap();
        }

        let state = Arc::new(crate::AppState::with_store(store));
        let lib_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(lib_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        let notify = embedded.library_change_notify();
        assert!(state.embedded.set(embedded).is_ok());

        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(crate::serve::SERVES_CHANGED, move |_| {
            let _ = signal_tx.send(());
        });
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id, change| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                invalidate_native(&app_for_invalidate, &state, id, change);
            }));

        reconcile_saved(&state, &gw.id).unwrap();
        fabric.settled_gateway(&gw.id).await.unwrap();
        assert!(state.invalidate_gateway_native(&gw.id).is_empty());

        fabric
            .shut_down_ingress_for_test(&gw.id, "gw-no-ds/p1")
            .await;
        assert_eq!(fabric.view(&gw.id).0.as_deref(), Some(STOPPED));
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::RestartOnly
        );

        while signal_rx.try_recv().is_ok() {}
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        reconcile_saved(&state, &gw.id).unwrap();
        fabric.settled_gateway(&gw.id).await.unwrap();

        assert!(signal_rx.try_recv().is_ok());
        tokio::time::timeout(Duration::from_secs(2), notified)
            .await
            .expect("recovery with zero connected devservers fires library_change_notify");
        assert_ne!(fabric.view(&gw.id).0.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p1.example.test")
            .is_ok());
    }

    #[tokio::test]
    async fn local_enrollment_routing_and_stopped_recovery_e2e() {
        use std::sync::atomic::AtomicUsize;
        use tauri::Manager;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id, change| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                invalidate_native(&app_for_invalidate, &state, id, change);
            }));

        // Bind UDP sockets for p1 and p2 ahead of discovery so discovery advertises real endpoints.
        let p1_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p2_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p1_udp_addr = p1_udp.local_addr().unwrap();
        let p2_udp_addr = p2_udp.local_addr().unwrap();
        let (p1_secret, p1_pub) = generate_secret();
        let (p2_secret, p2_pub) = generate_secret();

        #[derive(Clone)]
        struct AuthCodeRecord {
            challenge: String,
            wireguard_public_key: String,
        }

        struct MockGateway {
            origin: String,
            p1_pub: String,
            p1_endpoint: String,
            p2_pub: String,
            p2_endpoint: String,
            expected_client_key: Mutex<Option<String>>,
            codes: Mutex<std::collections::HashMap<String, AuthCodeRecord>>,
            pat_secret: String,
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = listener.local_addr().unwrap();
        let mock_origin = format!("http://{mock_addr}");
        let pat_secret = "pat-e2e-secret".to_string();
        let mock = Arc::new(MockGateway {
            origin: mock_origin.clone(),
            p1_pub: p1_pub.clone(),
            p1_endpoint: p1_udp_addr.to_string(),
            p2_pub: p2_pub.clone(),
            p2_endpoint: p2_udp_addr.to_string(),
            expected_client_key: Mutex::new(None),
            codes: Mutex::new(std::collections::HashMap::new()),
            pat_secret: pat_secret.clone(),
        });

        let router = axum::Router::new()
            .route(
                "/.well-known/chan-gateway",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move || {
                        let mock = Arc::clone(&mock);
                        async move {
                            axum::Json(serde_json::json!({
                                "kind": "chan-gateway",
                                "api_version": 1,
                                "identity_origin": mock.origin,
                                "mobile_authorize_url": format!("{}/mobile/authorize", mock.origin),
                                "mobile_entry_url": format!("{}/mobile/v1/devserver/entry", mock.origin),
                                "mobile_roster_url": format!("{}/mobile/v1/devservers", mock.origin),
                                "devserver_proxy_origin": "https://proxy.e2e.invalid",
                                "devserver_proxy_host_depth": 2,
                                "wireguard": {
                                    "mobile_enrollment": true,
                                    "endpoint": mock.p1_endpoint,
                                    "public_key": mock.p1_pub,
                                    "allowed_ips": ["10.7.0.1/32"],
                                    "persistent_keepalive": 5,
                                    "ingresses": [
                                        {
                                            "id": "p1",
                                            "endpoint": mock.p1_endpoint,
                                            "public_key": mock.p1_pub,
                                            "hosts": [{
                                                "name": "*.p1.proxy.e2e.invalid",
                                                "addresses": ["10.7.0.1"]
                                            }]
                                        },
                                        {
                                            "id": "p2",
                                            "endpoint": mock.p2_endpoint,
                                            "public_key": mock.p2_pub,
                                            "hosts": [{
                                                "name": "*.p2.proxy.e2e.invalid",
                                                "addresses": ["10.7.0.1"]
                                            }]
                                        }
                                    ]
                                }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/mobile/authorize",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                        let mock = Arc::clone(&mock);
                        async move {
                            assert_eq!(q.get("redirect_uri").map(String::as_str), Some("chan://auth/callback"));
                            assert_eq!(q.get("code_challenge_method").map(String::as_str), Some("S256"));
                            assert_eq!(q.get("scopes").map(String::as_str), Some("mobile.account"));
                            let wg_key = q.get("wireguard_public_key").cloned().unwrap();
                            assert_eq!(
                                Some(wg_key.as_str()),
                                mock.expected_client_key.lock().unwrap().as_deref()
                            );
                            let challenge = q.get("code_challenge").cloned().unwrap();
                            let state_param = q.get("state").cloned().unwrap();
                            let code = "code-once-1".to_string();
                            mock.codes.lock().unwrap().insert(
                                code.clone(),
                                AuthCodeRecord {
                                    challenge,
                                    wireguard_public_key: wg_key,
                                },
                            );
                            let location = format!("chan://auth/callback?code={code}&state={state_param}");
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::FOUND)
                                .header(axum::http::header::LOCATION, location)
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/mobile/authorize/redeem",
                axum::routing::post({
                    let mock = Arc::clone(&mock);
                    move |axum::Json(body): axum::Json<serde_json::Value>| {
                        let mock = Arc::clone(&mock);
                        async move {
                            let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
                            let verifier = body.get("code_verifier").and_then(|v| v.as_str()).unwrap_or("");
                            let Some(rec) = mock.codes.lock().unwrap().remove(code) else {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::GONE)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            };
                            let digest = Sha256::digest(verifier.as_bytes());
                            let expected_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
                            assert_eq!(expected_challenge, rec.challenge);
                            assert!(!rec.wireguard_public_key.is_empty());
                            let payload = serde_json::json!({
                                "id": "11111111-1111-1111-1111-111111111111",
                                "secret": mock.pat_secret,
                                "label": "ios-e2e",
                                "expires_at": null,
                                "wireguard": {
                                    "server_public_key": mock.p1_pub,
                                    "endpoint": mock.p1_endpoint,
                                    "addresses": ["10.7.0.2/32"],
                                    "allowed_ips": ["10.7.0.1/32"],
                                    "persistent_keepalive": 5,
                                    "hosts": [{
                                        "name": "*.p1.proxy.e2e.invalid",
                                        "addresses": ["10.7.0.1"]
                                    }],
                                    "ingresses": [
                                        {
                                            "id": "p1",
                                            "server_public_key": mock.p1_pub,
                                            "endpoint": mock.p1_endpoint,
                                            "hosts": [{
                                                "name": "*.p1.proxy.e2e.invalid",
                                                "addresses": ["10.7.0.1"]
                                            }]
                                        },
                                        {
                                            "id": "p2",
                                            "server_public_key": mock.p2_pub,
                                            "endpoint": mock.p2_endpoint,
                                            "hosts": [{
                                                "name": "*.p2.proxy.e2e.invalid",
                                                "addresses": ["10.7.0.1"]
                                            }]
                                        }
                                    ]
                                }
                            });
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header(axum::http::header::CONTENT_TYPE, "application/json")
                                .body(axum::body::Body::from(payload.to_string()))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/mobile/v1/devservers",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move |headers: axum::http::HeaderMap| {
                        let mock = Arc::clone(&mock);
                        async move {
                            let expected = format!("Bearer {}", mock.pat_secret);
                            let auth = headers
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok());
                            assert_eq!(auth, Some(expected.as_str()));
                            axum::Json(serde_json::json!([{
                                "owner_user_id": "22222222-2222-2222-2222-222222222222",
                                "owner": "alice",
                                "devserver_id": "d".repeat(64),
                                "label": "box",
                                "online": true,
                                "shared": false,
                                "proxy_origin": "https://alice--dddddddddddd.p1.proxy.e2e.invalid"
                            }]))
                        }
                    }
                }),
            );
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let registry = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        );
        let added = registry
            .add(chan_server::GatewayInput {
                url: mock_origin.clone(),
                label: Some("e2e".into()),
                wireguard: None,
            })
            .unwrap();
        let gw_id = added.id;

        // Generate client key through config::generate_wireguard_key against mock discovery.
        let outcome = crate::config::generate_wireguard_key(&store, &state.gateway_manager, &gw_id)
            .await
            .unwrap();
        let chan_server::WireguardKeyOutcome::Generated(entry) = outcome else {
            panic!("expected generated WireGuard key");
        };
        let client_public = entry.wireguard_public_key.unwrap();
        *mock.expected_client_key.lock().unwrap() = Some(client_public.clone());

        let (key_file, raw_config_json) = {
            let guard = store.lock().unwrap();
            let cfg = guard.get().unwrap();
            let row = cfg.gateways.iter().find(|g| g.id == gw_id).unwrap();
            let path = crate::wireguard_keys::selected_path(&guard.wireguard_dir(), row).unwrap();
            let raw = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
            (path, raw)
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let secret_text = std::fs::read_to_string(&key_file).unwrap();
        assert!(!raw_config_json.contains(secret_text.trim()));

        // Start real loopback peer tunnels admitting the generated client public key.
        let spawn_peer = |secret: chan_wireguard::x25519::StaticSecret,
                          udp: tokio::net::UdpSocket,
                          body: &'static str| {
            let client_pub = parse_public_key(&client_public).unwrap();
            let placeholder: SocketAddr = "127.0.0.1:9".parse().unwrap();
            let cfg = chan_wireguard::config::Config {
                private_key: secret,
                addresses: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.1".parse().unwrap(),
                    prefix: 32,
                }],
                mtu: None,
                peer: chan_wireguard::config::Peer {
                    public_key: client_pub,
                    preshared_key: None,
                    endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                    allowed_ips: vec![chan_wireguard::config::Cidr {
                        addr: "10.7.0.2".parse().unwrap(),
                        prefix: 32,
                    }],
                    persistent_keepalive: None,
                },
            };
            let tunnel = Tunnel::start_on(cfg, udp, placeholder).unwrap();
            let mut listener = tunnel.listen(0).unwrap();
            let port = listener.port();
            let hits = Arc::new(AtomicUsize::new(0));
            let task_hits = Arc::clone(&hits);
            let task = tokio::spawn(async move {
                loop {
                    let Ok(mut stream) = listener.accept().await else {
                        break;
                    };
                    let conn_hits = Arc::clone(&task_hits);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                            return;
                        }
                        conn_hits.fetch_add(1, Ordering::Relaxed);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            (tunnel, port, hits, task)
        };
        let (_t1, p1_http_port, p1_hits, p1_task) = spawn_peer(p1_secret, p1_udp, "p1-ok");
        let (_t2, p2_http_port, p2_hits, p2_task) = spawn_peer(p2_secret, p2_udp, "p2-ok");

        // Exercise OAuth /mobile/authorize + PKCE S256 + /mobile/authorize/redeem + /mobile/v1/devservers.
        let direct = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let discovery = crate::devserver::discover_gateway(&mock_origin)
            .await
            .unwrap();
        let verifier = "e2e-pkce-verifier-0123456789abcdef0123456789";
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let state_nonce = "state-e2e-1";
        let auth_url = url::Url::parse_with_params(
            &discovery.mobile_authorize_url,
            &[
                ("redirect_uri", "chan://auth/callback"),
                ("state", state_nonce),
                ("label", "ios-e2e"),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scopes", "mobile.account"),
                ("expires_in", "3600"),
                ("wireguard_public_key", client_public.as_str()),
            ],
        )
        .unwrap();
        let auth_resp = direct.get(auth_url).send().await.unwrap();
        assert_eq!(auth_resp.status(), reqwest::StatusCode::FOUND);
        let location = auth_resp
            .headers()
            .get(reqwest::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let callback_url = url::Url::parse(location).unwrap();
        assert_eq!(callback_url.scheme(), "chan");
        assert_eq!(callback_url.host_str(), Some("auth"));
        assert_eq!(callback_url.path(), "/callback");
        let callback_params: std::collections::HashMap<String, String> =
            callback_url.query_pairs().into_owned().collect();
        assert_eq!(
            callback_params.get("state").map(String::as_str),
            Some(state_nonce)
        );
        let code = callback_params.get("code").unwrap().clone();

        let redeem_url = format!("{mock_origin}/mobile/authorize/redeem");
        let redeem_resp = direct
            .post(&redeem_url)
            .json(&serde_json::json!({
                "code": code,
                "code_verifier": verifier,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(redeem_resp.status(), reqwest::StatusCode::OK);
        let redeem_json: serde_json::Value = redeem_resp.json().await.unwrap();
        let replay = direct
            .post(&redeem_url)
            .json(&serde_json::json!({
                "code": code,
                "code_verifier": verifier,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), reqwest::StatusCode::GONE);

        let token = redeem_json.get("secret").and_then(|v| v.as_str()).unwrap();
        let roster_resp = direct
            .get(&discovery.mobile_roster_url)
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(roster_resp.status(), reqwest::StatusCode::OK);
        let roster: Vec<serde_json::Value> = roster_resp.json().await.unwrap();
        assert_eq!(roster.len(), 1);

        let wg_params: crate::wireguard_keys::EnrollmentParams =
            serde_json::from_value(redeem_json.get("wireguard").cloned().unwrap()).unwrap();
        let prepared_enrollment = crate::wireguard_keys::prepare(
            &key_file,
            &client_public,
            discovery.wireguard.as_ref().unwrap(),
            &wg_params,
        )
        .unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            row.wireguard_enrolled_key = Some(client_public.clone());
            row.wireguard_enrollment = Some(prepared_enrollment.parameters(key_file.clone()));
            guard.save(&cfg).unwrap();
        }

        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let client = proxy_client(&fabric);
        let p1_url =
            format!("http://alice--dddddddddddd.p1.proxy.e2e.invalid:{p1_http_port}/probe");
        let p2_url =
            format!("http://alice--dddddddddddd.p2.proxy.e2e.invalid:{p2_http_port}/probe");
        assert_eq!(
            client
                .get(&p1_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p1-ok"
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 1);
        assert_eq!(p2_hits.load(Ordering::Relaxed), 0);
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p2_hits.load(Ordering::Relaxed), 1);

        // Protected unmapped IP fails via the proxy without bypassing to host.
        let unmapped_resp = client.get("http://10.7.0.1:1/probe").send().await.unwrap();
        assert_eq!(unmapped_resp.status(), reqwest::StatusCode::BAD_GATEWAY);

        let before: BTreeMap<String, u64> = fabric.ingress_instances(&gw_id).into_iter().collect();

        // Shut down p1's real tunnel driver and verify fail-closed + STOPPED view.
        fabric
            .shut_down_ingress_for_test(&gw_id, &format!("{gw_id}/p1"))
            .await;
        assert_eq!(fabric.view(&gw_id).0.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw_id, "https://alice--dddddddddddd.p1.proxy.e2e.invalid")
            .unwrap_err()
            .contains(STOPPED));
        assert!(fabric
            .require_destination(&gw_id, "https://alice--dddddddddddd.p2.proxy.e2e.invalid")
            .is_ok());
        assert_eq!(
            client.get(&p1_url).send().await.unwrap().status(),
            reqwest::StatusCode::BAD_GATEWAY
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 1);

        // Foreground reconcile_saved restarts only p1 and traffic succeeds again.
        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();
        let after: BTreeMap<String, u64> = fabric.ingress_instances(&gw_id).into_iter().collect();
        assert_ne!(
            after[&format!("{gw_id}/p1")],
            before[&format!("{gw_id}/p1")]
        );
        assert_eq!(
            after[&format!("{gw_id}/p2")],
            before[&format!("{gw_id}/p2")]
        );
        assert_ne!(fabric.view(&gw_id).0.as_deref(), Some(STOPPED));
        assert_eq!(
            client
                .get(&p1_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p1-ok"
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 2);
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p2_hits.load(Ordering::Relaxed), 2);

        p1_task.abort();
        p2_task.abort();
        server_task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires live wg-peer and mock-gateway harness"]
    async fn live_wg_peer_s5_stopped_recovery() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use tauri::{Listener, Manager};

        let mock_origin = std::env::var("CHAN_IOS_E2E_MOCK_ORIGIN")
            .expect("CHAN_IOS_E2E_MOCK_ORIGIN must be set");
        let client_priv_b64 = std::env::var("CHAN_IOS_E2E_CLIENT_PRIV")
            .expect("CHAN_IOS_E2E_CLIENT_PRIV must be set");
        let probe_red = std::env::var("CHAN_IOS_E2E_PROBE_RED").ok().as_deref() == Some("1");

        let priv_bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
            .decode(client_priv_b64.trim())
            .expect("decode client private key")
            .try_into()
            .expect("32-byte client key");
        let client_secret = chan_wireguard::x25519::StaticSecret::from(priv_bytes);
        let client_public = base64::engine::general_purpose::STANDARD
            .encode(chan_wireguard::x25519::PublicKey::from(&client_secret).as_bytes());

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let lib_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(lib_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        embedded.install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );
        let _ = state.embedded.set(embedded);

        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(crate::serve::SERVES_CHANGED, move |_| {
            let _ = signal_tx.send(());
        });
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id, change| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                invalidate_native(&app_for_invalidate, &state, id, change);
            }));

        let registry = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        );
        let added = registry
            .add(chan_server::GatewayInput {
                url: mock_origin.clone(),
                label: Some("s5-e2e".into()),
                wireguard: None,
            })
            .unwrap();
        let gw_id = added.id;

        let wg_dir = store.lock().unwrap().wireguard_dir();
        let key_file = crate::wireguard_keys::key_path(&wg_dir, &gw_id);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&wg_dir)
            .unwrap();
        std::fs::write(&key_file, format!("{}\n", client_priv_b64.trim())).unwrap();
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let discovery = crate::devserver::discover_gateway(&mock_origin)
            .await
            .unwrap();
        let direct = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let verifier = "s5-pkce-verifier-0123456789abcdef0123456789";
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let auth_url = url::Url::parse_with_params(
            &discovery.mobile_authorize_url,
            &[
                ("redirect_uri", "chan://auth/callback"),
                ("state", "s5-state-1"),
                ("label", "ios-s5"),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scopes", "mobile.account"),
                ("expires_in", "3600"),
                ("wireguard_public_key", client_public.as_str()),
            ],
        )
        .unwrap();
        let auth_resp = direct.get(auth_url).send().await.unwrap();
        assert_eq!(auth_resp.status(), reqwest::StatusCode::FOUND);
        let callback_url = url::Url::parse(
            auth_resp
                .headers()
                .get(reqwest::header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
        let code = callback_url
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        let redeem_json: serde_json::Value = direct
            .post(format!("{mock_origin}/mobile/authorize/redeem"))
            .json(&serde_json::json!({ "code": code, "code_verifier": verifier }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let pat_secret = redeem_json["secret"].as_str().unwrap().to_string();
        let wg_params: crate::wireguard_keys::EnrollmentParams =
            serde_json::from_value(redeem_json["wireguard"].clone()).unwrap();
        let prepared_enrollment = crate::wireguard_keys::prepare(
            &key_file,
            &client_public,
            discovery.wireguard.as_ref().unwrap(),
            &wg_params,
        )
        .unwrap();

        let gw_cfg = {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            row.wireguard_public_key = Some(client_public.clone());
            row.wireguard_key_file = Some(key_file.clone());
            row.wireguard_enrolled_key = Some(client_public);
            row.wireguard_enrollment = Some(prepared_enrollment.parameters(key_file));
            row.wireguard_protection = prepare(row).protection;
            let cloned = row.clone();
            guard.save(&cfg).unwrap();
            cloned
        };

        let roster_json: serde_json::Value = direct
            .get(&discovery.mobile_roster_url)
            .bearer_auth(&pat_secret)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let owner_user_id =
            uuid::Uuid::parse_str(roster_json["user_id"].as_str().unwrap()).unwrap();
        let devserver_id = roster_json["devservers"][0]["devserver_id"]
            .as_str()
            .unwrap()
            .to_string();
        let owner = roster_json["devservers"][0]["owner"]
            .as_str()
            .unwrap()
            .to_string();
        let label = roster_json["devservers"][0]["label"]
            .as_str()
            .unwrap()
            .to_string();
        let proxy_origin = roster_json["devservers"][0]["proxy_origin"]
            .as_str()
            .unwrap()
            .to_string();

        state.gateway_manager.seed_test_runtime(
            &gw_id,
            discovery,
            vec![crate::gateway::RosterDevserver {
                owner_user_id,
                owner: owner.clone(),
                devserver_id: devserver_id.clone(),
                label,
                online: true,
                shared: false,
                proxy_origin: Some(proxy_origin.clone()),
            }],
        );
        crate::auth::test_gateway_pats().lock().unwrap().insert(
            mock_origin.clone(),
            crate::auth::StoredPat {
                id: "pat-s5".into(),
                secret: pat_secret,
                label: "ios-s5".into(),
                expires_at: String::new(),
            },
        );

        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let synth_id = crate::gateway::synthesized_row_id(&gw_id, &owner, &devserver_id);
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();

        let p1_url = format!(
            "http://alice--{}.p1.localtest.me:8080/api/library/windows?via=s5-p1-initial",
            &devserver_id[..12]
        );
        let p2_url = format!(
            "http://alice--{}.p2.localtest.me:8080/api/library/windows?via=s5-p2-initial",
            &devserver_id[..12]
        );
        let p1_origin = format!(
            "https://alice--{}.p1.localtest.me:8080",
            &devserver_id[..12]
        );
        let p2_origin = format!(
            "https://alice--{}.p2.localtest.me:8080",
            &devserver_id[..12]
        );
        let client = proxy_client(&fabric);

        crate::devserver::with_test_wireguard_http(fabric.proxy_client(), async {
            assert_eq!(
                client.get(&p1_url).send().await.unwrap().status(),
                reqwest::StatusCode::OK
            );
            assert_eq!(
                client.get(&p2_url).send().await.unwrap().status(),
                reqwest::StatusCode::OK
            );

            crate::connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over live wg-peer");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-ctrl")
                .expect("w-ctrl in feed")
                .1;
            crate::mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open w-ctrl over live wg-peer");
            let active_remote_url = main.url().unwrap();

            let before_instances: BTreeMap<String, u64> =
                fabric.ingress_instances(&gw_id).into_iter().collect();
            let before_tunnels: BTreeMap<String, Tunnel> = fabric
                .ingress_tunnels_for_test(&gw_id)
                .into_iter()
                .collect();
            let p1_before = &before_tunnels[&format!("{gw_id}/p1")];
            let p2_before = &before_tunnels[&format!("{gw_id}/p2")];
            assert!(!p1_before.is_closed());
            assert!(!p2_before.is_closed());

            // Shut down p1 using real Tunnel::shut_down().
            fabric
                .shut_down_ingress_for_test(&gw_id, &format!("{gw_id}/p1"))
                .await;

            assert!(p1_before.is_closed());
            assert!(!p2_before.is_closed());

            let (summary, ingresses, _) = fabric.view(&gw_id);
            if probe_red {
                assert_eq!(summary.as_deref(), Some("connecting"));
            } else {
                assert_eq!(summary.as_deref(), Some(STOPPED));
            }
            assert_eq!(ingresses[0].status, STOPPED);
            assert_eq!(ingresses[1].status, "connected");
            assert_eq!(
                fabric.route_change(&gw_id, &prepare(&gw_cfg), true),
                RouteChange::RestartOnly
            );
            assert!(fabric
                .require_destination(&gw_id, &p1_origin)
                .unwrap_err()
                .contains(STOPPED));
            assert!(fabric.require_destination(&gw_id, &p2_origin).is_ok());

            let reconn_err =
                crate::reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                    .await
                    .expect_err("reconnect must fail closed while p1 is stopped");
            assert!(reconn_err.contains(STOPPED), "{reconn_err}");
            assert_eq!(
                main.url().unwrap(),
                active_remote_url,
                "failed WireGuard reconnect must keep main on the remote page"
            );

            let p1_stopped = client
                .get(format!(
                    "http://alice--{}.p1.localtest.me:8080/api/library/windows?via=s5-p1-stopped",
                    &devserver_id[..12]
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(p1_stopped.status(), reqwest::StatusCode::BAD_GATEWAY);

            let mid_instances: BTreeMap<String, u64> =
                fabric.ingress_instances(&gw_id).into_iter().collect();
            let mid_tunnels: BTreeMap<String, Tunnel> = fabric
                .ingress_tunnels_for_test(&gw_id)
                .into_iter()
                .collect();
            assert_eq!(
                mid_instances[&format!("{gw_id}/p2")],
                before_instances[&format!("{gw_id}/p2")]
            );
            assert!(!mid_tunnels[&format!("{gw_id}/p2")].is_closed());
            let p2_sibling = client
                .get(format!(
                    "http://alice--{}.p2.localtest.me:8080/api/library/windows?via=s5-p2-sibling",
                    &devserver_id[..12]
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(p2_sibling.status(), reqwest::StatusCode::OK);

            // Foreground resume sequence.
            fabric.suspend();
            let ticket = fabric.resume_ticket();
            fabric.settled_gateway(&gw_id).await.unwrap();
            while signal_rx.try_recv().is_ok() {}
            assert!(fabric.resume(ticket));
            reconcile_saved(&state, &gw_id).unwrap();
            fabric.settled_gateway(&gw_id).await.unwrap();

            let after_instances: BTreeMap<String, u64> =
                fabric.ingress_instances(&gw_id).into_iter().collect();
            let after_tunnels: BTreeMap<String, Tunnel> = fabric
                .ingress_tunnels_for_test(&gw_id)
                .into_iter()
                .collect();
            let p1_after = &after_tunnels[&format!("{gw_id}/p1")];
            let p2_after = &after_tunnels[&format!("{gw_id}/p2")];
            assert_ne!(
                after_instances[&format!("{gw_id}/p1")],
                before_instances[&format!("{gw_id}/p1")]
            );
            assert_eq!(
                after_instances[&format!("{gw_id}/p2")],
                before_instances[&format!("{gw_id}/p2")]
            );
            assert!(!p1_after.is_closed());
            assert!(!p2_after.is_closed());
            assert_ne!(fabric.view(&gw_id).0.as_deref(), Some(STOPPED));
            assert!(fabric.require_destination(&gw_id, &p1_origin).is_ok());

            crate::reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("reconnect succeeds after foreground tunnel recovery");

            let p1_recovered = client
                .get(format!(
                    "http://alice--{}.p1.localtest.me:8080/api/library/windows?via=s5-p1-recovered",
                    &devserver_id[..12]
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(p1_recovered.status(), reqwest::StatusCode::OK);
            let p2_recovered = client
                .get(format!(
                    "http://alice--{}.p2.localtest.me:8080/api/library/windows?via=s5-p2-recovered",
                    &devserver_id[..12]
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(p2_recovered.status(), reqwest::StatusCode::OK);
        })
        .await;

        crate::auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&mock_origin);
    }

    pub(crate) struct LoopbackPeerForwarder {
        _tunnel: Tunnel,
        pub(crate) endpoint: String,
        pub(crate) public_key: String,
        pub(crate) http_port: u16,
        pub(crate) hits: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for LoopbackPeerForwarder {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    pub(crate) async fn start_loopback_peer_forwarder(
        client_public_key: &str,
        upstream: SocketAddr,
    ) -> LoopbackPeerForwarder {
        let (peer_secret, peer_public) = generate_secret();
        let client_pub = parse_public_key(client_public_key).unwrap();
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_addr = udp.local_addr().unwrap();
        let placeholder: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let config = chan_wireguard::config::Config {
            private_key: peer_secret,
            addresses: vec![chan_wireguard::config::Cidr {
                addr: "10.7.0.1".parse().unwrap(),
                prefix: 32,
            }],
            mtu: None,
            peer: chan_wireguard::config::Peer {
                public_key: client_pub,
                preshared_key: None,
                endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                allowed_ips: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.2".parse().unwrap(),
                    prefix: 32,
                }],
                persistent_keepalive: None,
            },
        };
        let tunnel = Tunnel::start_on(config, udp, placeholder).unwrap();
        let mut listener = tunnel.listen(0).unwrap();
        let http_port = listener.port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let task_hits = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            loop {
                let Ok(mut stream) = listener.accept().await else {
                    break;
                };
                let conn_hits = Arc::clone(&task_hits);
                tokio::spawn(async move {
                    conn_hits.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut target) = tokio::net::TcpStream::connect(upstream).await {
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
                    }
                });
            }
        });
        LoopbackPeerForwarder {
            _tunnel: tunnel,
            endpoint: udp_addr.to_string(),
            public_key: peer_public,
            http_port,
            hits,
            task,
        }
    }

    #[tokio::test]
    async fn ios17_floor_gates_mobile_enrollment_key_generation_and_routes() {
        use std::sync::atomic::AtomicBool;
        let major = 17;

        // Public unprotected destination that remains reachable even when WireGuard refuses.
        let public_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public_addr = public_listener.local_addr().unwrap();
        let public_router =
            axum::Router::new().route("/probe", axum::routing::get(|| async { "public-ok" }));
        let public_task = tokio::spawn(async move {
            axum::serve(public_listener, public_router).await.unwrap();
        });

        let p1_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p1_udp_addr = p1_udp.local_addr().unwrap();
        let (p1_secret, p1_pub) = generate_secret();
        let p1_endpoint = p1_udp_addr.to_string();

        let mobile_enrollment = Arc::new(AtomicBool::new(true));
        let disc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let disc_origin = format!("http://{}", disc_listener.local_addr().unwrap());
        let disc_origin_route = disc_origin.clone();
        let p1_endpoint_route = p1_endpoint.clone();
        let p1_pub_route = p1_pub.clone();
        let enroll_flag = Arc::clone(&mobile_enrollment);
        let disc_router = axum::Router::new().route(
            "/.well-known/chan-gateway",
            axum::routing::get(move || {
                let origin = disc_origin_route.clone();
                let endpoint = p1_endpoint_route.clone();
                let pubkey = p1_pub_route.clone();
                let flag = Arc::clone(&enroll_flag);
                async move {
                    axum::Json(serde_json::json!({
                        "kind": "chan-gateway",
                        "api_version": 1,
                        "identity_origin": origin,
                        "mobile_authorize_url": format!("{origin}/mobile/authorize"),
                        "mobile_entry_url": format!("{origin}/mobile/v1/devserver/entry"),
                        "mobile_roster_url": format!("{origin}/mobile/v1/devservers"),
                        "devserver_proxy_origin": "https://proxy.f1f2.invalid",
                        "devserver_proxy_host_depth": 2,
                        "wireguard": {
                            "mobile_enrollment": flag.load(Ordering::Relaxed),
                            "endpoint": endpoint,
                            "public_key": pubkey,
                            "allowed_ips": ["10.7.0.1/32"],
                            "persistent_keepalive": 5,
                            "ingresses": [{
                                "id": "p1",
                                "endpoint": endpoint,
                                "public_key": pubkey,
                                "hosts": [{
                                    "name": "*.p1.f1f2.invalid",
                                    "addresses": ["10.7.0.1"]
                                }]
                            }]
                        }
                    }))
                }
            }),
        );
        let disc_task = tokio::spawn(async move {
            axum::serve(disc_listener, disc_router).await.unwrap();
        });

        // Fabric #1: iOS below the 17.0 floor refuses key generation and tunnel activation.
        let dir1 = tempfile::tempdir().unwrap();
        let store1 = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir1.path().join("config.json"),
        )));
        let state1 = Arc::new(crate::AppState::with_store(Arc::clone(&store1)));
        let fabric1 = Fabric::bind().await.unwrap();
        fabric1.set_capability(crate::ios_proxy_floor::require_supported_version(major - 1));
        assert!(state1
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric1))
            .is_ok());

        let reg1 = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store1),
            Arc::clone(&state1.gateway_remove_hook),
            Arc::clone(&state1.gateway_manager),
        );
        let gw1 = reg1
            .add(chan_server::GatewayInput {
                url: disc_origin.clone(),
                label: Some("ios16".into()),
                wireguard: None,
            })
            .unwrap();
        let key_err =
            crate::config::generate_wireguard_key(&store1, &state1.gateway_manager, &gw1.id)
                .await
                .unwrap_err();
        assert!(key_err.contains("iOS 17"), "{key_err}");

        let pre_key = crate::wireguard_keys::generate(dir1.path(), "gw-pre").unwrap();
        let mut pre_gw = gateway();
        pre_gw.id = "gw-pre".into();
        pre_gw.wireguard_public_key = Some(pre_key.public_key.clone());
        pre_gw.wireguard_enrolled_key = Some(pre_key.public_key);
        pre_gw.wireguard_key_file = Some(pre_key.path.clone());
        pre_gw.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: pre_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![crate::config::WireguardIngress {
                id: "p1".into(),
                endpoint: p1_endpoint.clone(),
                public_key: p1_pub.clone(),
                hosts: vec![crate::config::WireguardHost {
                    name: "*.p1.f1f2.invalid".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let pre_prepared = prepare(&pre_gw);
        pre_gw.wireguard_protection = pre_prepared.protection.clone();
        fabric1.reconcile(&pre_gw, pre_prepared).unwrap();
        fabric1.settled().await.unwrap();
        assert!(fabric1.policy.lock().unwrap().rows["gw-pre"]
            .routes
            .is_empty());
        assert!(fabric1
            .view("gw-pre")
            .2
            .as_deref()
            .is_some_and(|r| r.contains("iOS 17")));
        assert!(fabric1
            .require_destination("gw-pre", "https://tenant.p1.f1f2.invalid")
            .unwrap_err()
            .contains("iOS 17"));
        let client1 = proxy_client(&fabric1);
        assert_eq!(
            client1
                .get("http://tenant.p1.f1f2.invalid:8080/probe")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_GATEWAY
        );
        let public_url = format!("http://localhost.:{}/probe", public_addr.port());
        assert!(fabric1.require_destination("gw-pre", &public_url).is_ok());
        assert_eq!(
            client1
                .get(&public_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "public-ok"
        );

        // Fabric #2: iOS 17 permits discovery-gated key generation and routes protected traffic.
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir2.path().join("config.json"),
        )));
        let state2 = Arc::new(crate::AppState::with_store(Arc::clone(&store2)));
        let fabric2 = Fabric::bind().await.unwrap();
        fabric2.set_capability(crate::ios_proxy_floor::require_supported_version(major));
        assert!(state2
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric2))
            .is_ok());

        let reg2 = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store2),
            Arc::clone(&state2.gateway_remove_hook),
            Arc::clone(&state2.gateway_manager),
        );
        let gw2 = reg2
            .add(chan_server::GatewayInput {
                url: disc_origin.clone(),
                label: Some("ios17".into()),
                wireguard: None,
            })
            .unwrap();

        mobile_enrollment.store(false, Ordering::Relaxed);
        let not_offered =
            crate::config::generate_wireguard_key(&store2, &state2.gateway_manager, &gw2.id)
                .await
                .unwrap();
        assert!(matches!(
            not_offered,
            chan_server::WireguardKeyOutcome::NotOffered
        ));

        mobile_enrollment.store(true, Ordering::Relaxed);
        let outcome =
            crate::config::generate_wireguard_key(&store2, &state2.gateway_manager, &gw2.id)
                .await
                .unwrap();
        let chan_server::WireguardKeyOutcome::Generated(entry) = outcome else {
            panic!("expected Generated WireGuard key on iOS 17");
        };
        let client_public = entry.wireguard_public_key.unwrap();
        let key_file = {
            let guard = store2.lock().unwrap();
            let cfg = guard.get().unwrap();
            let row = cfg.gateways.iter().find(|g| g.id == gw2.id).unwrap();
            crate::wireguard_keys::selected_path(&guard.wireguard_dir(), row).unwrap()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let peer_cfg = chan_wireguard::config::Config {
            private_key: p1_secret,
            addresses: vec![chan_wireguard::config::Cidr {
                addr: "10.7.0.1".parse().unwrap(),
                prefix: 32,
            }],
            mtu: None,
            peer: chan_wireguard::config::Peer {
                public_key: parse_public_key(&client_public).unwrap(),
                preshared_key: None,
                endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                allowed_ips: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.2".parse().unwrap(),
                    prefix: 32,
                }],
                persistent_keepalive: None,
            },
        };
        let peer_tunnel =
            Tunnel::start_on(peer_cfg, p1_udp, "127.0.0.1:9".parse().unwrap()).unwrap();
        let mut peer_listener = peer_tunnel.listen(0).unwrap();
        let peer_port = peer_listener.port();
        let peer_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer_hits_task = Arc::clone(&peer_hits);
        let peer_task = tokio::spawn(async move {
            loop {
                let Ok(mut stream) = peer_listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&peer_hits_task);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                    hits.fetch_add(1, Ordering::Relaxed);
                    let body = "ios17-wg-ok";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let discovery = crate::devserver::discover_gateway(&disc_origin)
            .await
            .unwrap();
        let wg_params: crate::wireguard_keys::EnrollmentParams =
            serde_json::from_value(serde_json::json!({
                "server_public_key": p1_pub,
                "endpoint": p1_endpoint,
                "addresses": ["10.7.0.2/32"],
                "allowed_ips": ["10.7.0.1/32"],
                "persistent_keepalive": 5,
                "hosts": [{ "name": "*.p1.f1f2.invalid", "addresses": ["10.7.0.1"] }],
                "ingresses": [{
                    "id": "p1",
                    "server_public_key": p1_pub,
                    "endpoint": p1_endpoint,
                    "hosts": [{ "name": "*.p1.f1f2.invalid", "addresses": ["10.7.0.1"] }]
                }]
            }))
            .unwrap();
        let prepared = crate::wireguard_keys::prepare(
            &key_file,
            &client_public,
            discovery.wireguard.as_ref().unwrap(),
            &wg_params,
        )
        .unwrap();
        {
            let mut guard = store2.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw2.id).unwrap();
            row.wireguard_enrolled_key = Some(client_public);
            row.wireguard_enrollment = Some(prepared.parameters(key_file));
            guard.save(&cfg).unwrap();
        }
        reconcile_saved(&state2, &gw2.id).unwrap();
        fabric2.settled_gateway(&gw2.id).await.unwrap();
        assert!(fabric2
            .require_destination(&gw2.id, "https://tenant.p1.f1f2.invalid")
            .is_ok());
        let client2 = proxy_client(&fabric2);
        assert_eq!(
            client2
                .get(format!("http://tenant.p1.f1f2.invalid:{peer_port}/probe"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "ios17-wg-ok"
        );
        assert_eq!(peer_hits.load(Ordering::Relaxed), 1);

        peer_task.abort();
        disc_task.abort();
        public_task.abort();
    }

    #[tokio::test]
    async fn enrolled_two_ingress_discovery_retire_and_reconcile_recovery() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let p1_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p2_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p1_udp_addr = p1_udp.local_addr().unwrap();
        let p2_udp_addr = p2_udp.local_addr().unwrap();
        let (p1_secret, p1_pub) = generate_secret();
        let (p2_secret, p2_pub) = generate_secret();

        struct MockDisc {
            origin: String,
            p1_pub: String,
            p1_endpoint: String,
            p2_pub: String,
            p2_endpoint: String,
            include_p1: Mutex<bool>,
            codes: Mutex<std::collections::HashMap<String, String>>,
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let mock = Arc::new(MockDisc {
            origin: origin.clone(),
            p1_pub,
            p1_endpoint: p1_udp_addr.to_string(),
            p2_pub,
            p2_endpoint: p2_udp_addr.to_string(),
            include_p1: Mutex::new(true),
            codes: Mutex::new(std::collections::HashMap::new()),
        });

        let router = axum::Router::new()
            .route(
                "/.well-known/chan-gateway",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move || {
                        let mock = Arc::clone(&mock);
                        async move {
                            let with_p1 = *mock.include_p1.lock().unwrap();
                            let mut ingresses = Vec::new();
                            if with_p1 {
                                ingresses.push(serde_json::json!({
                                    "id": "p1",
                                    "endpoint": mock.p1_endpoint,
                                    "public_key": mock.p1_pub,
                                    "hosts": [{ "name": "*.p1.f2f3.invalid", "addresses": ["10.7.0.1"] }]
                                }));
                            }
                            ingresses.push(serde_json::json!({
                                "id": "p2",
                                "endpoint": mock.p2_endpoint,
                                "public_key": mock.p2_pub,
                                "hosts": [{ "name": "*.p2.f2f3.invalid", "addresses": ["10.7.0.1"] }]
                            }));
                            let (primary_ep, primary_pk) = if with_p1 {
                                (&mock.p1_endpoint, &mock.p1_pub)
                            } else {
                                (&mock.p2_endpoint, &mock.p2_pub)
                            };
                            axum::Json(serde_json::json!({
                                "kind": "chan-gateway",
                                "api_version": 1,
                                "identity_origin": mock.origin,
                                "mobile_authorize_url": format!("{}/mobile/authorize", mock.origin),
                                "mobile_entry_url": format!("{}/mobile/v1/devserver/entry", mock.origin),
                                "mobile_roster_url": format!("{}/mobile/v1/devservers", mock.origin),
                                "devserver_proxy_origin": "https://proxy.f2f3.invalid",
                                "devserver_proxy_host_depth": 2,
                                "wireguard": {
                                    "mobile_enrollment": true,
                                    "endpoint": primary_ep,
                                    "public_key": primary_pk,
                                    "allowed_ips": ["10.7.0.1/32"],
                                    "persistent_keepalive": 5,
                                    "ingresses": ingresses
                                }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/mobile/authorize",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                        let mock = Arc::clone(&mock);
                        async move {
                            let challenge = q.get("code_challenge").cloned().unwrap();
                            let state_param = q.get("state").cloned().unwrap();
                            let code = "code-f2f3".to_string();
                            mock.codes.lock().unwrap().insert(code.clone(), challenge);
                            let location = format!("chan://auth/callback?code={code}&state={state_param}");
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::FOUND)
                                .header(axum::http::header::LOCATION, location)
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/mobile/authorize/redeem",
                axum::routing::post({
                    let mock = Arc::clone(&mock);
                    move |axum::Json(body): axum::Json<serde_json::Value>| {
                        let mock = Arc::clone(&mock);
                        async move {
                            let code = body["code"].as_str().unwrap_or("");
                            let verifier = body["code_verifier"].as_str().unwrap_or("");
                            let challenge = mock.codes.lock().unwrap().remove(code).unwrap();
                            let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD
                                .encode(Sha256::digest(verifier.as_bytes()));
                            assert_eq!(expected, challenge);
                            axum::Json(serde_json::json!({
                                "id": "11111111-1111-1111-1111-111111111111",
                                "secret": "pat-f2f3",
                                "label": "ios-f2f3",
                                "expires_at": null,
                                "wireguard": {
                                    "server_public_key": mock.p1_pub,
                                    "endpoint": mock.p1_endpoint,
                                    "addresses": ["10.7.0.2/32"],
                                    "allowed_ips": ["10.7.0.1/32"],
                                    "persistent_keepalive": 5,
                                    "hosts": [{ "name": "*.p1.f2f3.invalid", "addresses": ["10.7.0.1"] }],
                                    "ingresses": [
                                        {
                                            "id": "p1",
                                            "server_public_key": mock.p1_pub,
                                            "endpoint": mock.p1_endpoint,
                                            "hosts": [{ "name": "*.p1.f2f3.invalid", "addresses": ["10.7.0.1"] }]
                                        },
                                        {
                                            "id": "p2",
                                            "server_public_key": mock.p2_pub,
                                            "endpoint": mock.p2_endpoint,
                                            "hosts": [{ "name": "*.p2.f2f3.invalid", "addresses": ["10.7.0.1"] }]
                                        }
                                    ]
                                }
                            }))
                        }
                    }
                }),
            );
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let registry = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        );
        let added = registry
            .add(chan_server::GatewayInput {
                url: origin.clone(),
                label: Some("f2f3".into()),
                wireguard: None,
            })
            .unwrap();
        let gw_id = added.id;

        let chan_server::WireguardKeyOutcome::Generated(entry) =
            crate::config::generate_wireguard_key(&store, &state.gateway_manager, &gw_id)
                .await
                .unwrap()
        else {
            panic!("expected Generated key");
        };
        let client_public = entry.wireguard_public_key.unwrap();
        let key_file = {
            let guard = store.lock().unwrap();
            let cfg = guard.get().unwrap();
            let row = cfg.gateways.iter().find(|g| g.id == gw_id).unwrap();
            crate::wireguard_keys::selected_path(&guard.wireguard_dir(), row).unwrap()
        };

        let spawn_peer = |secret: chan_wireguard::x25519::StaticSecret,
                          udp: tokio::net::UdpSocket,
                          body: &'static str| {
            let cfg = chan_wireguard::config::Config {
                private_key: secret,
                addresses: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.1".parse().unwrap(),
                    prefix: 32,
                }],
                mtu: None,
                peer: chan_wireguard::config::Peer {
                    public_key: parse_public_key(&client_public).unwrap(),
                    preshared_key: None,
                    endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                    allowed_ips: vec![chan_wireguard::config::Cidr {
                        addr: "10.7.0.2".parse().unwrap(),
                        prefix: 32,
                    }],
                    persistent_keepalive: None,
                },
            };
            let tunnel = Tunnel::start_on(cfg, udp, "127.0.0.1:9".parse().unwrap()).unwrap();
            let mut listener = tunnel.listen(0).unwrap();
            let port = listener.port();
            let hits = Arc::new(AtomicUsize::new(0));
            let task_hits = Arc::clone(&hits);
            let task = tokio::spawn(async move {
                loop {
                    let Ok(mut stream) = listener.accept().await else {
                        break;
                    };
                    let conn_hits = Arc::clone(&task_hits);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                            return;
                        }
                        conn_hits.fetch_add(1, Ordering::Relaxed);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            (tunnel, port, hits, task)
        };
        let (_t1, p1_port, p1_hits, p1_task) = spawn_peer(p1_secret, p1_udp, "p1-ok");
        let (_t2, p2_port, p2_hits, p2_task) = spawn_peer(p2_secret, p2_udp, "p2-ok");

        let direct = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let discovery = crate::devserver::discover_gateway(&origin).await.unwrap();
        let verifier = "f2f3-pkce-verifier-0123456789abcdef0123456789";
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let auth_url = url::Url::parse_with_params(
            &discovery.mobile_authorize_url,
            &[
                ("redirect_uri", "chan://auth/callback"),
                ("state", "st-f2f3"),
                ("label", "ios"),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scopes", "mobile.account"),
                ("expires_in", "3600"),
                ("wireguard_public_key", client_public.as_str()),
            ],
        )
        .unwrap();
        let auth_resp = direct.get(auth_url).send().await.unwrap();
        let callback = url::Url::parse(
            auth_resp
                .headers()
                .get(reqwest::header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
        let code = callback
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        let redeem_json: serde_json::Value = direct
            .post(format!("{origin}/mobile/authorize/redeem"))
            .json(&serde_json::json!({ "code": code, "code_verifier": verifier }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let wg_params: crate::wireguard_keys::EnrollmentParams =
            serde_json::from_value(redeem_json["wireguard"].clone()).unwrap();
        let prepared_enrollment = crate::wireguard_keys::prepare(
            &key_file,
            &client_public,
            discovery.wireguard.as_ref().unwrap(),
            &wg_params,
        )
        .unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            row.wireguard_enrolled_key = Some(client_public);
            row.wireguard_enrollment = Some(prepared_enrollment.parameters(key_file));
            guard.save(&cfg).unwrap();
        }
        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let client = proxy_client(&fabric);
        let p1_url = format!("http://alice--dddddddddddd.p1.f2f3.invalid:{p1_port}/probe");
        let p2_url = format!("http://alice--dddddddddddd.p2.f2f3.invalid:{p2_port}/probe");
        assert_eq!(
            client
                .get(&p1_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p1-ok"
        );
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 1);
        assert_eq!(p2_hits.load(Ordering::Relaxed), 1);

        let before: BTreeMap<String, u64> = fabric.ingress_instances(&gw_id).into_iter().collect();

        // Discovery drops p1 while leaving p2 intact.
        *mock.include_p1.lock().unwrap() = false;
        let disc_without_p1 = crate::devserver::discover_gateway(&origin).await.unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            assert!(reconcile_discovery(row, &disc_without_p1).unwrap());
            guard.save(&cfg).unwrap();
        }
        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let after_retire: BTreeMap<String, u64> =
            fabric.ingress_instances(&gw_id).into_iter().collect();
        assert!(!after_retire.contains_key(&format!("{gw_id}/p1")));
        assert_eq!(
            after_retire[&format!("{gw_id}/p2")],
            before[&format!("{gw_id}/p2")]
        );
        assert!(fabric
            .require_destination(&gw_id, "https://tenant.p1.f2f3.invalid")
            .is_err());
        assert_eq!(
            client.get(&p1_url).send().await.unwrap().status(),
            reqwest::StatusCode::BAD_GATEWAY
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 1);
        assert!(fabric
            .require_destination(&gw_id, "https://tenant.p2.f2f3.invalid")
            .is_ok());
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p2_hits.load(Ordering::Relaxed), 2);

        // Discovery re-advertises p1; reconcile_discovery + reconcile_saved starts a fresh p1 tunnel.
        *mock.include_p1.lock().unwrap() = true;
        let disc_with_p1 = crate::devserver::discover_gateway(&origin).await.unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            assert!(reconcile_discovery(row, &disc_with_p1).unwrap());
            guard.save(&cfg).unwrap();
        }
        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let after_restore: BTreeMap<String, u64> =
            fabric.ingress_instances(&gw_id).into_iter().collect();
        assert_ne!(
            after_restore[&format!("{gw_id}/p1")],
            before[&format!("{gw_id}/p1")]
        );
        assert_eq!(
            after_restore[&format!("{gw_id}/p2")],
            before[&format!("{gw_id}/p2")]
        );
        assert_eq!(
            client
                .get(&p1_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p1-ok"
        );
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 2);
        assert_eq!(p2_hits.load(Ordering::Relaxed), 3);

        p1_task.abort();
        p2_task.abort();
        server_task.abort();
    }

    fn push_script(fabric: &Fabric, ingress_id: &str, step: ScriptedRefreshStep) {
        fabric
            .refresh_scripts
            .lock()
            .unwrap()
            .entry(ingress_id.to_string())
            .or_default()
            .push_back(step);
    }

    fn ingress_calls(fabric: &Fabric, ingress_id: &str) -> u64 {
        fabric
            .per_ingress_calls
            .lock()
            .unwrap()
            .get(ingress_id)
            .copied()
            .unwrap_or(0)
    }

    fn enrolled_two_ingress_gateway(id: &str, dir: &std::path::Path) -> Gateway {
        let key = crate::wireguard_keys::generate(dir, id).unwrap();
        let mut gw = gateway();
        gw.id = id.into();
        gw.wireguard_public_key = Some(key.public_key.clone());
        gw.wireguard_enrolled_key = Some(key.public_key.clone());
        gw.wireguard_key_file = Some(key.path.clone());
        let ingress = |ingress_id: &str, key_byte: u8, port: u16| crate::config::WireguardIngress {
            id: ingress_id.into(),
            endpoint: format!("127.0.0.1:{port}"),
            public_key: base64::engine::general_purpose::STANDARD.encode([key_byte; 32]),
            hosts: vec![crate::config::WireguardHost {
                name: format!("*.{ingress_id}.example.test"),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }],
        };
        gw.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![ingress("p1", 11, 9), ingress("p2", 12, 10)],
        });
        let prepared = prepare(&gw);
        gw.wireguard_protection = prepared.protection;
        gw
    }

    fn manual_with_networks(
        dir: &std::path::Path,
        filename: &str,
        id: &str,
        addresses: &str,
        allowed_ips: &str,
        hosts: Vec<crate::config::WireguardHost>,
    ) -> Gateway {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(filename);
        let (client_secret, _) = generate_secret();
        let (_, peer_pub) = generate_secret();
        std::fs::write(
            &path,
            format!(
                "[Interface]\nPrivateKey = {}\nAddress = {addresses}\n[Peer]\nPublicKey = {peer_pub}\nEndpoint = 127.0.0.1:9\nAllowedIPs = {allowed_ips}\n",
                base64::engine::general_purpose::STANDARD.encode(client_secret.to_bytes()),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gw = gateway();
        gw.id = id.into();
        gw.wireguard = Some(path);
        gw.wireguard_hosts = hosts;
        let prepared = prepare(&gw);
        gw.wireguard_protection = prepared.protection;
        gw
    }

    fn delayed_result(delay: Duration, result: Result<(), String>) -> RefreshResult {
        async move {
            tokio::time::sleep(delay).await;
            result
        }
        .boxed()
        .shared()
    }

    fn pending_result() -> RefreshResult {
        futures::future::pending::<Result<(), String>>()
            .boxed()
            .shared()
    }

    #[tokio::test(start_paused = true)]
    async fn targeted_answering_ingress_returns_immediately_and_silent_times_out_at_bound() {
        let wait = Duration::from_secs(12);

        // Answering target returns as soon as its handshake completes.
        let start = tokio::time::Instant::now();
        let result =
            drive_targeted_wait(delayed_result(Duration::from_millis(100), Ok(())), wait).await;
        assert_eq!(result, Ok(()));
        assert_eq!(start.elapsed(), Duration::from_millis(100));

        // Silent target waits the full 12s bound and returns TimedOut.
        let start = tokio::time::Instant::now();
        let fut = drive_targeted_wait(pending_result(), wait);
        tokio::pin!(fut);
        assert!(tokio::time::timeout(Duration::from_secs(11), &mut fut)
            .await
            .is_err());
        assert_eq!(fut.await, Err(RefreshError::TimedOut));
        assert_eq!(start.elapsed(), wait);

        // Second answering call stays pending before its 100ms answer so
        // unconditional early success is ruled out, then returns Ok at 100ms.
        let start = tokio::time::Instant::now();
        let second = drive_targeted_wait(delayed_result(Duration::from_millis(100), Ok(())), wait);
        tokio::pin!(second);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut second)
            .await
            .is_err());
        assert_eq!(second.await, Ok(()));
        assert_eq!(start.elapsed(), Duration::from_millis(100));

        // A failure on the exact expiry tick is reported as Failed, not TimedOut.
        let expiry = tokio::time::Instant::now() + wait;
        let at_expiry = async move {
            tokio::time::sleep_until(expiry).await;
            Err("target failed at expiry".to_string())
        }
        .boxed()
        .shared();
        assert_eq!(
            drive_targeted_wait(at_expiry, wait).await,
            Err(RefreshError::Failed("target failed at expiry".into()))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn gateway_wide_zero_answers_waits_full_bound_even_with_expired_stamps() {
        tokio::time::advance(Duration::from_secs(20)).await;
        let start = tokio::time::Instant::now();
        let expired = start - Duration::from_secs(5);
        let wait = Duration::from_secs(12);
        let fut = drive_gateway_wide_wait(
            vec![
                ClaimedRefresh {
                    instance: 1,
                    refresh_id: 1,
                    result: pending_result(),
                    partial_deadline: expired,
                },
                ClaimedRefresh {
                    instance: 2,
                    refresh_id: 2,
                    result: pending_result(),
                    partial_deadline: expired,
                },
            ],
            wait,
        );
        tokio::pin!(fut);
        assert!(tokio::time::timeout(Duration::from_secs(11), &mut fut)
            .await
            .is_err());
        assert_eq!(fut.await, Err(RefreshError::TimedOut));
        assert_eq!(start.elapsed(), wait);
    }

    #[tokio::test(start_paused = true)]
    async fn gateway_wide_newly_started_outstanding_ingress_gets_full_wait() {
        let start = tokio::time::Instant::now();
        let wait = Duration::from_secs(12);
        let fut = drive_gateway_wide_wait(
            vec![
                ClaimedRefresh {
                    instance: 1,
                    refresh_id: 10,
                    result: delayed_result(Duration::from_millis(100), Ok(())),
                    partial_deadline: start + wait,
                },
                ClaimedRefresh {
                    instance: 2,
                    refresh_id: 20,
                    result: pending_result(),
                    partial_deadline: start + wait,
                },
            ],
            wait,
        );
        tokio::pin!(fut);
        assert!(tokio::time::timeout(Duration::from_secs(11), &mut fut)
            .await
            .is_err());
        assert_eq!(fut.await, Ok(vec![(1, 10)]));
        assert_eq!(start.elapsed(), wait);
    }

    #[tokio::test(start_paused = true)]
    async fn gateway_wide_reused_expired_p2_returns_when_second_p1_answers() {
        tokio::time::advance(Duration::from_secs(20)).await;
        let start = tokio::time::Instant::now();
        let expired = start - Duration::from_secs(1);
        let wait = Duration::from_secs(12);
        let fut = drive_gateway_wide_wait(
            vec![
                ClaimedRefresh {
                    instance: 1,
                    refresh_id: 10,
                    result: delayed_result(Duration::from_millis(100), Ok(())),
                    partial_deadline: start + wait,
                },
                ClaimedRefresh {
                    instance: 2,
                    refresh_id: 20,
                    result: pending_result(),
                    partial_deadline: expired,
                },
            ],
            wait,
        );
        tokio::pin!(fut);
        // Must stay pending until the newly started p1 actually answers.
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut fut)
            .await
            .is_err());
        assert_eq!(fut.await, Ok(vec![(1, 10)]));
        assert_eq!(start.elapsed(), Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn gateway_wide_last_answer_early_finishes_before_partial_deadline() {
        let start = tokio::time::Instant::now();
        let wait = Duration::from_secs(12);
        let result = drive_gateway_wide_wait(
            vec![
                ClaimedRefresh {
                    instance: 1,
                    refresh_id: 10,
                    result: delayed_result(Duration::from_millis(100), Ok(())),
                    partial_deadline: start + wait,
                },
                ClaimedRefresh {
                    instance: 2,
                    refresh_id: 20,
                    result: delayed_result(Duration::from_millis(250), Ok(())),
                    partial_deadline: start + wait,
                },
            ],
            wait,
        )
        .await;
        assert_eq!(result, Ok(vec![(1, 10), (2, 20)]));
        assert_eq!(start.elapsed(), Duration::from_millis(250));
    }

    #[tokio::test(start_paused = true)]
    async fn gateway_wide_failure_after_first_success_and_simultaneous_with_expiry_both_fail() {
        let wait = Duration::from_secs(12);

        // Failure arriving after the first ingress already succeeded still fails the call.
        let start = tokio::time::Instant::now();
        let after_first = drive_gateway_wide_wait(
            vec![
                ClaimedRefresh {
                    instance: 1,
                    refresh_id: 1,
                    result: delayed_result(Duration::from_millis(100), Ok(())),
                    partial_deadline: start + wait,
                },
                ClaimedRefresh {
                    instance: 2,
                    refresh_id: 2,
                    result: delayed_result(
                        Duration::from_millis(500),
                        Err("p2 failed after p1".into()),
                    ),
                    partial_deadline: start + wait,
                },
            ],
            wait,
        )
        .await;
        assert_eq!(
            after_first,
            Err(RefreshError::Failed("p2 failed after p1".into()))
        );
        assert_eq!(start.elapsed(), Duration::from_millis(500));

        // Failure landing on the exact expiry tick must never be masked by partial success.
        let start = tokio::time::Instant::now();
        let expiry = start + wait;
        let fail_at_expiry = async move {
            tokio::time::sleep_until(expiry).await;
            Err("p2 failed at expiry".to_string())
        }
        .boxed()
        .shared();
        let at_expiry = drive_gateway_wide_wait(
            vec![
                ClaimedRefresh {
                    instance: 1,
                    refresh_id: 3,
                    result: delayed_result(Duration::from_millis(100), Ok(())),
                    partial_deadline: expiry,
                },
                ClaimedRefresh {
                    instance: 2,
                    refresh_id: 4,
                    result: fail_at_expiry,
                    partial_deadline: expiry,
                },
            ],
            wait,
        )
        .await;
        assert_eq!(
            at_expiry,
            Err(RefreshError::Failed("p2 failed at expiry".into()))
        );
        assert_eq!(start.elapsed(), wait);

        // Failure ready simultaneously when an expired sibling triggers immediate partial deadline.
        let start = tokio::time::Instant::now();
        let expired = start - Duration::from_secs(1);
        let at_p1_tick = start + Duration::from_millis(100);
        let fail_on_p1 = async move {
            tokio::time::sleep_until(at_p1_tick).await;
            Err("p2 failed on expired tick".to_string())
        }
        .boxed()
        .shared();
        let on_expired = drive_gateway_wide_wait(
            vec![
                ClaimedRefresh {
                    instance: 1,
                    refresh_id: 5,
                    result: delayed_result(Duration::from_millis(100), Ok(())),
                    partial_deadline: start + wait,
                },
                ClaimedRefresh {
                    instance: 2,
                    refresh_id: 6,
                    result: fail_on_p1,
                    partial_deadline: expired,
                },
            ],
            wait,
        )
        .await;
        assert_eq!(
            on_expired,
            Err(RefreshError::Failed("p2 failed on expired tick".into()))
        );
    }

    #[tokio::test]
    async fn overlapping_p1_p2_and_p2_none_preserve_p2_claim_and_wake_backoff_without_second_handshake(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let gw = enrolled_two_ingress_gateway("gw-overlap", dir.path());
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        let p1_id = format!("{}/p1", gw.id);
        let p2_id = format!("{}/p2", gw.id);
        let p1_origin = "https://app.p1.example.test";
        let p2_origin = "https://app.p2.example.test";
        let owner_p1 = RefreshOwner::test_owner(101);
        let owner_p2 = RefreshOwner::test_owner(202);
        let owner_extra = RefreshOwner::test_owner(303);

        // Script p1 to answer immediately on each call; hold p2 on a single handshake.
        let p2_started = Arc::new(tokio::sync::Notify::new());
        let p2_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        push_script(
            &fabric,
            &p2_id,
            ScriptedRefreshStep {
                started: Some(Arc::clone(&p2_started)),
                gate: Some(Arc::clone(&p2_gate)),
                result: Ok(()),
            },
        );

        // 1. p2 times out into backoff, retaining owner_p2 in retry_claims.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(
                    &gw.id,
                    Some(p2_origin),
                    Duration::from_millis(60),
                    owner_p2,
                )
                .await,
            Err(RefreshError::TimedOut)
        );
        p2_started.notified().await;
        assert_eq!(ingress_calls(&fabric, &p2_id), 1);

        // 2. Overlapping p1 targeted call succeeds immediately without disturbing p2's claim.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(&gw.id, Some(p1_origin), LONG_WAIT, owner_p1)
                .await,
            Ok(())
        );
        assert_eq!(ingress_calls(&fabric, &p2_id), 1);

        // 3. Overlapping gateway-wide (origin: None) call succeeds partially via p1 while p2's
        //    partial_deadline is already expired; scoped release must drop only GATEWAY_DIRECT
        //    and preserve owner_p2's retry claim.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(
                    &gw.id,
                    None,
                    Duration::from_millis(60),
                    RefreshOwner::GATEWAY_DIRECT,
                )
                .await,
            Ok(())
        );
        assert_eq!(ingress_calls(&fabric, &p2_id), 1);

        // Another transient owner times out on p2 then exits cleanly via release_owner_claims
        // without disturbing owner_p2.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(
                    &gw.id,
                    Some(p2_origin),
                    Duration::from_millis(30),
                    owner_extra,
                )
                .await,
            Err(RefreshError::TimedOut)
        );
        fabric.release_owner_claims(&gw.id, owner_extra);
        assert_eq!(ingress_calls(&fabric, &p2_id), 1);

        // 4. p2 answers while owner_p2 is in backoff: owner_p2 wakes immediately, while
        //    GATEWAY_DIRECT and owner_extra stay pending because their claims were released.
        let p2_wake = fabric.refresh_answered_for_origin(&gw.id, Some(p2_origin), owner_p2);
        p2_gate.close();
        tokio::time::timeout(Duration::from_secs(2), p2_wake)
            .await
            .expect("owner_p2 backoff must wake when p2 answers");
        assert!(tokio::time::timeout(
            Duration::from_millis(40),
            fabric.refresh_answered_for_origin(&gw.id, None, RefreshOwner::GATEWAY_DIRECT),
        )
        .await
        .is_err());
        assert!(tokio::time::timeout(
            Duration::from_millis(40),
            fabric.refresh_answered_for_origin(&gw.id, Some(p2_origin), owner_extra),
        )
        .await
        .is_err());

        // 5. owner_p2's retry consumes the kept answer with zero second handshake.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(&gw.id, Some(p2_origin), LONG_WAIT, owner_p2)
                .await,
            Ok(())
        );
        assert_eq!(
            ingress_calls(&fabric, &p2_id),
            1,
            "p2 must not start a second handshake after owner_p2 joins its kept answer"
        );
        assert!(tokio::time::timeout(
            Duration::from_millis(40),
            fabric.refresh_answered_for_origin(&gw.id, Some(p2_origin), owner_p2),
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn gated_old_completion_across_matching_reconcile_same_id_replacement_and_suspend_resume()
    {
        let dir = tempfile::tempdir().unwrap();
        let gw = enrolled_two_ingress_gateway("gw-gated", dir.path());
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        let p1_id = format!("{}/p1", gw.id);
        let p1_origin = "https://app.p1.example.test";
        let owner_old = RefreshOwner::test_owner(1);
        let owner_new = RefreshOwner::test_owner(2);

        // Case 1: Matching reconcile preserves the ingress instance; gated old completion succeeds.
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        *fabric.post_answer_barrier.lock().unwrap() =
            Some((Arc::clone(&reached), Arc::clone(&release)));
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        let fab_clone = Arc::clone(&fabric);
        let gw_id = gw.id.clone();
        let matching = tokio::spawn(async move {
            fab_clone
                .refresh_gateway_for_origin(&gw_id, Some(p1_origin), LONG_WAIT, owner_old)
                .await
        });
        reached.notified().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        release.close();
        assert_eq!(matching.await.unwrap(), Ok(()));

        // Case 2: Same-id replacement gives p1 a fresh instance; old completion is rejected and
        // must not disturb the replacement instance's live refresh.
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        *fabric.post_answer_barrier.lock().unwrap() =
            Some((Arc::clone(&reached), Arc::clone(&release)));
        let new_started = Arc::new(tokio::sync::Notify::new());
        let new_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: Some(Arc::clone(&new_started)),
                gate: Some(Arc::clone(&new_gate)),
                result: Ok(()),
            },
        );
        let fab_clone = Arc::clone(&fabric);
        let gw_id = gw.id.clone();
        let replaced_old = tokio::spawn(async move {
            fab_clone
                .refresh_gateway_for_origin(&gw_id, Some(p1_origin), LONG_WAIT, owner_old)
                .await
        });
        reached.notified().await;
        fabric.mark_closed_for_test(&gw.id, &p1_id);
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        let fab_clone = Arc::clone(&fabric);
        let gw_id = gw.id.clone();
        let replaced_new = tokio::spawn(async move {
            fab_clone
                .refresh_gateway_for_origin(&gw_id, Some(p1_origin), LONG_WAIT, owner_new)
                .await
        });
        new_started.notified().await;
        let calls_before_old_release = ingress_calls(&fabric, &p1_id);
        release.close();
        let old_err = replaced_old
            .await
            .unwrap()
            .expect_err("old completion must reject after same-id replacement");
        assert!(
            old_err.to_string().contains("changed during refresh"),
            "{old_err}"
        );
        new_gate.close();
        assert_eq!(replaced_new.await.unwrap(), Ok(()));
        assert_eq!(ingress_calls(&fabric, &p1_id), calls_before_old_release);

        // Case 3: Suspend + resume advances lifecycle; pre-suspend answer is rejected and must
        // not touch the post-resume refresh.
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        *fabric.post_answer_barrier.lock().unwrap() =
            Some((Arc::clone(&reached), Arc::clone(&release)));
        let post_started = Arc::new(tokio::sync::Notify::new());
        let post_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: Some(Arc::clone(&post_started)),
                gate: Some(Arc::clone(&post_gate)),
                result: Ok(()),
            },
        );
        let fab_clone = Arc::clone(&fabric);
        let gw_id = gw.id.clone();
        let pre_suspend = tokio::spawn(async move {
            fab_clone
                .refresh_gateway_for_origin(&gw_id, Some(p1_origin), LONG_WAIT, owner_old)
                .await
        });
        reached.notified().await;
        fabric.suspend();
        assert!(fabric.resume(fabric.resume_ticket()));
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        let fab_clone = Arc::clone(&fabric);
        let gw_id = gw.id.clone();
        let post_resume = tokio::spawn(async move {
            fab_clone
                .refresh_gateway_for_origin(&gw_id, Some(p1_origin), LONG_WAIT, owner_new)
                .await
        });
        post_started.notified().await;
        let calls_before_old_release = ingress_calls(&fabric, &p1_id);
        release.close();
        let old_err = pre_suspend
            .await
            .unwrap()
            .expect_err("pre-suspend answer must reject after suspend+resume");
        assert!(
            old_err.to_string().contains("superseded by suspend"),
            "{old_err}"
        );
        post_gate.close();
        assert_eq!(post_resume.await.unwrap(), Ok(()));
        assert_eq!(ingress_calls(&fabric, &p1_id), calls_before_old_release);
    }

    #[tokio::test]
    async fn gateway_wide_reused_expired_partial_deadline_does_not_restart_long_wait() {
        let dir = tempfile::tempdir().unwrap();
        let gw = enrolled_two_ingress_gateway("gw-deadline", dir.path());
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        let p1_id = format!("{}/p1", gw.id);
        let p2_id = format!("{}/p2", gw.id);
        let p1_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let p2_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: None,
                gate: Some(Arc::clone(&p1_gate)),
                result: Ok(()),
            },
        );
        push_script(
            &fabric,
            &p2_id,
            ScriptedRefreshStep {
                started: None,
                gate: Some(Arc::clone(&p2_gate)),
                result: Ok(()),
            },
        );

        // First gateway-wide call holds both ingresses and expires at 300ms.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(
                    &gw.id,
                    None,
                    Duration::from_millis(300),
                    RefreshOwner::GATEWAY_DIRECT,
                )
                .await,
            Err(RefreshError::TimedOut)
        );

        // Answer p1 while p2 stays silent.
        p1_gate.close();
        tokio::time::timeout(
            Duration::from_secs(2),
            fabric.refresh_answered_for_origin(&gw.id, None, RefreshOwner::GATEWAY_DIRECT),
        )
        .await
        .expect("p1 answer must wake gateway-wide backoff");

        // Second gateway-wide call joins p1's kept answer and p2's expired stamp
        // with a 10s wait and must finish well under 1s.
        let started = std::time::Instant::now();
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(
                    &gw.id,
                    None,
                    Duration::from_secs(10),
                    RefreshOwner::GATEWAY_DIRECT,
                )
                .await,
            Ok(())
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "reused expired p2 stalled for {:?}",
            started.elapsed()
        );

        // Third gateway-wide call spawns a fresh p1 while rejoining the still-held p2:
        // claim_refresh must preserve p2's expired partial_deadline instead of resetting
        // it to now + 10s.
        let p1_second_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: None,
                gate: Some(Arc::clone(&p1_second_gate)),
                result: Ok(()),
            },
        );
        let release_p1 = Arc::clone(&p1_second_gate);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            release_p1.close();
        });
        let started = std::time::Instant::now();
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(
                    &gw.id,
                    None,
                    Duration::from_secs(10),
                    RefreshOwner::GATEWAY_DIRECT,
                )
                .await,
            Ok(())
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "rejoining expired p2 on a fresh p1 stalled for {:?}",
            started.elapsed()
        );
        assert_eq!(ingress_calls(&fabric, &p2_id), 1);
    }

    #[tokio::test]
    async fn post_suspend_partial_ingress_refusal_admits_p1_refuses_p2_and_warms_live_routes() {
        let dir = tempfile::tempdir().unwrap();
        let gw = enrolled_two_ingress_gateway("gw-partial", dir.path());
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        let p1_id = format!("{}/p1", gw.id);
        let p2_id = format!("{}/p2", gw.id);
        let p1_origin = "https://app.p1.example.test";
        let p2_origin = "https://app.p2.example.test";
        let public_origin = "https://public.example.net";
        let owner = RefreshOwner::test_owner(42);

        // Suspend, mark p2 closed so reconcile must restart it, inject startup failure on p2.
        fabric.suspend();
        fabric.mark_closed_for_test(&gw.id, &p2_id);
        fabric
            .start_failures
            .lock()
            .unwrap()
            .insert(p2_id.clone(), "simulated stack init failure".into());
        assert!(fabric.resume(fabric.resume_ticket()));
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        // Row unparked because gateway_refusal is None; aggregate view still reports p2's error.
        assert!(!fabric.policy.lock().unwrap().rows[&gw.id].suspended);
        let (_, view_ingresses, view_refusal) = fabric.view(&gw.id);
        assert!(view_refusal
            .as_deref()
            .is_some_and(|r| r.contains("simulated stack init failure")));
        assert!(view_ingresses
            .iter()
            .any(|item| item.id == "p2" && item.status.contains("simulated stack init failure")));

        // (a) Healthy p1 is admitted by require_destination and refreshes cleanly.
        fabric.require_destination(&gw.id, p1_origin).unwrap();
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(&gw.id, Some(p1_origin), LONG_WAIT, owner)
                .await,
            Ok(())
        );
        let calls_after_p1 = ingress_calls(&fabric, &p1_id);
        assert_eq!(calls_after_p1, 1);

        // (b) Refused p2 is refused with its exact error, while healthy p1 is still warmed.
        let p2_req_err = fabric.require_destination(&gw.id, p2_origin).unwrap_err();
        assert!(
            p2_req_err.contains("simulated stack init failure"),
            "{p2_req_err}"
        );
        let p2_refresh_err = fabric
            .refresh_gateway_for_origin(&gw.id, Some(p2_origin), LONG_WAIT, owner)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            p2_refresh_err.contains("simulated stack init failure"),
            "{p2_refresh_err}"
        );
        assert!(
            ingress_calls(&fabric, &p1_id) > calls_after_p1,
            "missing target must still warm healthy sibling p1"
        );

        // Clear p1's warming answer by refreshing p1 so public-host warming starts a fresh call.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(&gw.id, Some(p1_origin), LONG_WAIT, owner)
                .await,
            Ok(())
        );
        let calls_before_public = ingress_calls(&fabric, &p1_id);

        // (c) Public host is admitted and succeeds immediately while warming healthy p1.
        fabric.require_destination(&gw.id, public_origin).unwrap();
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(&gw.id, Some(public_origin), LONG_WAIT, owner)
                .await,
            Ok(())
        );
        assert!(
            ingress_calls(&fabric, &p1_id) > calls_before_public,
            "public target must still warm healthy sibling p1"
        );

        // On a second Fabric with capability = Err, public host is still admitted while p1 refuses.
        let unsupported = Fabric::bind().await.unwrap();
        unsupported.set_capability(Err("WireGuard requires iOS 17".into()));
        unsupported.reconcile(&gw, prepare(&gw)).unwrap();
        unsupported.settled().await.unwrap();
        unsupported
            .require_destination(&gw.id, public_origin)
            .unwrap();
        assert_eq!(
            unsupported
                .refresh_gateway_for_origin(&gw.id, Some(public_origin), LONG_WAIT, owner)
                .await,
            Ok(())
        );
        assert!(unsupported
            .require_destination(&gw.id, p1_origin)
            .unwrap_err()
            .contains("iOS 17"));

        // (d) Active retirement fence still refuses require_destination while
        //     refresh_gateway_for_origin stays unaffected (recover_gateway awaits
        //     settled_gateway instead), and whole-gateway refusal keeps the row
        //     parked and refuses both destination and refresh.
        let fence = fabric.hold_retirement_for_test(&gw.id);
        assert!(fabric
            .require_destination(&gw.id, p1_origin)
            .unwrap_err()
            .contains("still closing"));
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(&gw.id, Some(p1_origin), LONG_WAIT, owner)
                .await,
            Ok(())
        );
        fence.cancel();
        fabric.require_destination(&gw.id, p1_origin).unwrap();

        fabric.suspend();
        assert!(fabric.resume(fabric.resume_ticket()));
        let mut broken = gw.clone();
        broken.wireguard_enrollment.as_mut().unwrap().key_file = dir.path().join("missing.key");
        fabric.reconcile(&broken, prepare(&broken)).unwrap();
        assert!(fabric.policy.lock().unwrap().rows[&gw.id].suspended);
        assert!(fabric.require_destination(&gw.id, p1_origin).is_err());
        assert!(fabric
            .refresh_gateway_for_origin(&gw.id, Some(p1_origin), LONG_WAIT, owner)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn resolver_matches_connect_proxy_global_priority_and_manual_dns() {
        let dir = tempfile::tempdir().unwrap();
        let fabric_manual = fabric().await;

        // (a) Manual wg-quick without wireguard_hosts (manual_no_hosts == true) targets its
        //     manual ingress for unmapped DNS hostnames before declaring public.
        let manual_gw = manual_with_networks(
            dir.path(),
            "manual-no-hosts.conf",
            "gw-manual",
            "10.8.0.2/32",
            "10.8.0.0/24",
            Vec::new(),
        );
        let prepared_manual = prepare(&manual_gw);
        assert!(prepared_manual.manual_no_hosts);
        fabric_manual
            .reconcile(&manual_gw, prepared_manual)
            .unwrap();
        fabric_manual.settled().await.unwrap();
        {
            let policy = fabric_manual.policy.lock().unwrap();
            assert!(matches!(
                resolve_target_ingress(&policy, &manual_gw.id, "https://any.manual.example", true),
                TargetIngress::ManualDns(ManualDnsTarget::Live { idx: 0, .. })
            ));
        }
        assert!(
            fabric_manual
                .target_ingress_instance(&manual_gw.id, "https://any.manual.example")
                .is_some(),
            "manual DNS gateway without hosts must expose its live ingress instance"
        );
        let manual_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_script(
            &fabric_manual,
            &manual_gw.id,
            ScriptedRefreshStep {
                started: None,
                gate: Some(Arc::clone(&manual_gate)),
                result: Ok(()),
            },
        );
        assert_eq!(
            fabric_manual
                .refresh_gateway_for_origin(
                    &manual_gw.id,
                    Some("https://any.manual.example"),
                    Duration::from_millis(60),
                    RefreshOwner::INGRESS_DIRECT,
                )
                .await,
            Err(RefreshError::TimedOut)
        );
        manual_gate.close();
        tokio::time::timeout(
            Duration::from_secs(2),
            fabric_manual.refresh_answered_for_origin(
                &manual_gw.id,
                Some("https://any.manual.example"),
                RefreshOwner::INGRESS_DIRECT,
            ),
        )
        .await
        .expect("manual DNS backoff wakes when manual tunnel answers");
        assert_eq!(
            fabric_manual
                .refresh_gateway_for_origin(
                    &manual_gw.id,
                    Some("https://any.manual.example"),
                    LONG_WAIT,
                    RefreshOwner::INGRESS_DIRECT,
                )
                .await,
            Ok(())
        );
        fabric_manual.deny(&manual_gw.id).unwrap();
        fabric_manual.settled().await.unwrap();

        // (b) Hostless enrolled survivor has manual_no_hosts == false: retired protected host
        //     refuses cleanly while unmapped public host stays Unprotected.
        let mut survivor = enrolled_two_ingress_gateway("gw-survivor", dir.path());
        survivor
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses
            .truncate(1);
        survivor.wireguard_enrollment.as_mut().unwrap().ingresses[0]
            .hosts
            .clear();
        survivor.wireguard_protection.hosts = vec!["*.retired.example.test".into()];
        let prepared_survivor = prepare(&survivor);
        assert!(!prepared_survivor.manual_no_hosts);
        fabric_manual
            .reconcile(&survivor, prepared_survivor)
            .unwrap();
        fabric_manual.settled().await.unwrap();
        {
            let policy = fabric_manual.policy.lock().unwrap();
            assert!(matches!(
                resolve_target_ingress(
                    &policy,
                    &survivor.id,
                    "https://app.retired.example.test",
                    true
                ),
                TargetIngress::Missing(_)
            ));
            assert_eq!(
                resolve_target_ingress(&policy, &survivor.id, "https://public.example.net", true),
                TargetIngress::Unprotected
            );
        }
        assert!(fabric_manual
            .require_destination(&survivor.id, "https://app.retired.example.test")
            .is_err());
        fabric_manual
            .require_destination(&survivor.id, "https://public.example.net")
            .unwrap();
        fabric_manual.deny(&survivor.id).unwrap();
        fabric_manual.settled().await.unwrap();

        // (c)-(h) Global cross-gateway priority, wildcard/apex, case, trailing dot, port, IPv6.
        let fabric_global = fabric().await;
        let gw_early = manual_with_networks(
            dir.path(),
            "early.conf",
            "gw-secret-early",
            "10.7.0.2/32, fd00::2/128",
            "10.7.0.1/32, fd00::/64",
            vec![
                crate::config::WireguardHost {
                    name: "*.shared.example.test".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                },
                crate::config::WireguardHost {
                    name: "*.p1.example.test".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                },
            ],
        );
        let gw_late = manual_with_networks(
            dir.path(),
            "late.conf",
            "gw-late",
            "10.7.0.3/32",
            "10.7.0.1/32",
            vec![crate::config::WireguardHost {
                name: "app.shared.example.test".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }],
        );
        fabric_global
            .reconcile(&gw_early, prepare(&gw_early))
            .unwrap();
        fabric_global
            .reconcile(&gw_late, prepare(&gw_late))
            .unwrap();
        fabric_global.settled().await.unwrap();

        {
            let policy = fabric_global.policy.lock().unwrap();
            // (c) Earlier wildcard shadows later exact host, and earlier IP shadows later IP.
            assert!(matches!(
                resolve_target_ingress(
                    &policy,
                    &gw_early.id,
                    "https://app.shared.example.test",
                    true
                ),
                TargetIngress::Ingress { idx: 0, .. }
            ));
            assert_eq!(
                resolve_target_ingress(
                    &policy,
                    &gw_late.id,
                    "https://app.shared.example.test",
                    true
                ),
                TargetIngress::ConflictingOwner
            );
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_early.id, "https://10.7.0.1", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
            assert_eq!(
                resolve_target_ingress(&policy, &gw_late.id, "https://10.7.0.1", true),
                TargetIngress::ConflictingOwner
            );

            // (d) Wildcard matches one or more labels, never apex or non-dot suffix.
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_early.id, "https://a.p1.example.test", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_early.id, "https://a.b.p1.example.test", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
            assert_eq!(
                resolve_target_ingress(&policy, &gw_early.id, "https://p1.example.test", true),
                TargetIngress::Unprotected
            );
            assert_eq!(
                resolve_target_ingress(&policy, &gw_early.id, "https://xp1.example.test", true),
                TargetIngress::Unprotected
            );

            // (e) ASCII case insensitivity.
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_early.id, "https://A.P1.EXAMPLE.TEST", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));

            // (f) Single trailing dot mapped; double trailing dot not mapped; empty inner label
            //     fails closed via retained host protection.
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_early.id, "https://a.p1.example.test.", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
            assert_eq!(
                resolve_target_ingress(&policy, &gw_early.id, "https://a.p1.example.test..", true),
                TargetIngress::Unprotected
            );
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_early.id, "https://a..p1.example.test", true),
                TargetIngress::Missing(_)
            ));

            // Loopback bypass parity: pin against a policy that protects localhost,
            // 127.0.0.0/8, and ::1/128 so bypass (Unprotected) and non-bypass (Missing)
            // are both non-vacuous.
            let mut loopback_policy = Policy::default();
            loopback_policy.rows.insert(
                "gw-loopback".into(),
                Row {
                    routes: Vec::new(),
                    desired: Vec::new(),
                    protection: WireguardProtection {
                        hosts: vec!["localhost".into()],
                        networks: vec!["127.0.0.0/8".into(), "::1/128".into()],
                    },
                    enabled: true,
                    gateway_refusal: None,
                    configured: true,
                    suspended: false,
                    order: 0,
                    ingress_refusals: Vec::new(),
                    manual_no_hosts: false,
                },
            );
            assert_eq!(
                resolve_target_ingress(
                    &loopback_policy,
                    "gw-loopback",
                    "https://LOCALHOST:8443",
                    true,
                ),
                TargetIngress::Unprotected
            );
            assert_eq!(
                resolve_target_ingress(
                    &loopback_policy,
                    "gw-loopback",
                    "https://127.0.0.1:8443",
                    true,
                ),
                TargetIngress::Unprotected
            );
            assert_eq!(
                resolve_target_ingress(&loopback_policy, "gw-loopback", "https://[::1]:8443", true,),
                TargetIngress::Unprotected
            );
            assert!(matches!(
                resolve_target_ingress(
                    &loopback_policy,
                    "gw-loopback",
                    "https://localhost.:8443",
                    true,
                ),
                TargetIngress::Missing(_)
            ));
            assert!(matches!(
                resolve_target_ingress(
                    &loopback_policy,
                    "gw-loopback",
                    "https://127.0.0.2:8443",
                    true,
                ),
                TargetIngress::Missing(_)
            ));
            assert!(matches!(
                resolve_target_ingress(
                    &loopback_policy,
                    "gw-loopback",
                    "https://[::ffff:127.0.0.1]:8443",
                    true,
                ),
                TargetIngress::Missing(_)
            ));

            // (g) Non-default port ignored for routing.
            assert!(matches!(
                resolve_target_ingress(
                    &policy,
                    &gw_early.id,
                    "https://a.p1.example.test:8443",
                    true
                ),
                TargetIngress::Ingress { idx: 0, .. }
            ));

            // (h) Bracketed IPv6 with non-default port.
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_early.id, "https://[fd00::1]:8443", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
        }

        // Intentional shadow refusal in require_destination and generic error without sibling ID.
        let req_shadow_err = fabric_global
            .require_destination(&gw_late.id, "https://app.shared.example.test")
            .unwrap_err();
        assert_eq!(req_shadow_err, CONFLICTING_OWNER);
        assert!(!req_shadow_err.contains(&gw_early.id));
        let ref_shadow_err = fabric_global
            .refresh_gateway_for_origin(
                &gw_late.id,
                Some("https://app.shared.example.test"),
                LONG_WAIT,
                RefreshOwner::INGRESS_DIRECT,
            )
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(ref_shadow_err, CONFLICTING_OWNER);
        assert!(!ref_shadow_err.contains(&gw_early.id));

        // (i) & (j) Both mapped-v6 alias directions, exact-before-alias global priority, and
        //           ::/0 not capturing IPv4 (mirroring chan-wireguard proxy.rs:6874-6898).
        let fabric_alias = fabric().await;
        let gw_mapped = manual_with_networks(
            dir.path(),
            "mapped.conf",
            "gw-mapped",
            "fd00::10/128",
            "::ffff:10.7.0.0/120",
            Vec::new(),
        );
        let gw_v4 = manual_with_networks(
            dir.path(),
            "v4.conf",
            "gw-v4",
            "10.7.0.99/32",
            "10.7.0.2/32",
            Vec::new(),
        );
        fabric_alias
            .reconcile(&gw_mapped, prepare(&gw_mapped))
            .unwrap();
        fabric_alias.reconcile(&gw_v4, prepare(&gw_v4)).unwrap();
        fabric_alias.settled().await.unwrap();
        {
            let policy = fabric_alias.policy.lock().unwrap();
            // Pass A exact family beats earlier-ordered mapped-v6 alias.
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_v4.id, "https://10.7.0.2", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
            assert_eq!(
                resolve_target_ingress(&policy, &gw_mapped.id, "https://10.7.0.2", true),
                TargetIngress::ConflictingOwner
            );
            // Pass A exact IPv6 matches ::ffff:10.7.0.2 directly on gw_mapped.
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_mapped.id, "https://[::ffff:10.7.0.2]", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
            assert_eq!(
                resolve_target_ingress(&policy, &gw_v4.id, "https://[::ffff:10.7.0.2]", true),
                TargetIngress::ConflictingOwner
            );
        }

        // Removing gw_v4 lets Pass B route IPv4 10.7.0.2 through gw_mapped's ::ffff:10.7.0.0/120.
        fabric_alias.deny(&gw_v4.id).unwrap();
        fabric_alias.settled().await.unwrap();
        {
            let policy = fabric_alias.policy.lock().unwrap();
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_mapped.id, "https://10.7.0.2", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
        }

        // Reverse alias direction: [::ffff:10.7.0.2] routes through an IPv4-only tunnel in Pass B.
        let fabric_rev = fabric().await;
        fabric_rev.reconcile(&gw_v4, prepare(&gw_v4)).unwrap();
        fabric_rev.settled().await.unwrap();
        {
            let policy = fabric_rev.policy.lock().unwrap();
            assert!(matches!(
                resolve_target_ingress(&policy, &gw_v4.id, "https://[::ffff:10.7.0.2]", true),
                TargetIngress::Ingress { idx: 0, .. }
            ));
        }

        // IPv6 default route ::/0 must never capture IPv4 authorities.
        let fabric_broad = fabric().await;
        let gw_broad = manual_with_networks(
            dir.path(),
            "broad.conf",
            "gw-broad",
            "fd00::20/128",
            "::/0",
            Vec::new(),
        );
        fabric_broad
            .reconcile(&gw_broad, prepare(&gw_broad))
            .unwrap();
        fabric_broad.settled().await.unwrap();
        {
            let policy = fabric_broad.policy.lock().unwrap();
            assert_eq!(
                resolve_target_ingress(&policy, &gw_broad.id, "https://10.7.0.2", true),
                TargetIngress::Unprotected
            );
        }
    }

    #[tokio::test]
    async fn manual_no_hosts_require_destination_admits_public_dns_without_capability() {
        let dir = tempfile::tempdir().unwrap();
        let gw = manual_with_networks(
            dir.path(),
            "manual-nocap.conf",
            "gw-manual-nocap",
            "10.7.0.2/32",
            "10.7.0.0/24",
            Vec::new(),
        );
        let fabric = Fabric::bind().await.unwrap();
        fabric.set_capability(Err("WireGuard requires iOS 17".into()));
        let prepared = prepare(&gw);
        assert!(prepared.manual_no_hosts);
        fabric.reconcile(&gw, prepared).unwrap();
        fabric.settled().await.unwrap();

        fabric
            .require_destination(&gw.id, "https://tenant.public.example")
            .expect(
                "manual_no_hosts DNS must stay admitted in require_destination without capability",
            );
        assert!(fabric
            .require_destination(&gw.id, "https://10.7.0.1")
            .unwrap_err()
            .contains("iOS 17"));
        assert!(fabric
            .refresh_gateway_for_origin(
                &gw.id,
                Some("https://tenant.public.example"),
                LONG_WAIT,
                RefreshOwner::INGRESS_DIRECT,
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("iOS 17"));
    }

    #[tokio::test]
    async fn manual_no_hosts_require_destination_admits_public_dns_when_tunnel_closed() {
        let dir = tempfile::tempdir().unwrap();
        let gw = manual_with_networks(
            dir.path(),
            "manual-closed.conf",
            "gw-manual-closed",
            "10.7.0.2/32",
            "10.7.0.0/24",
            Vec::new(),
        );
        let fabric = fabric().await;
        let prepared = prepare(&gw);
        assert!(prepared.manual_no_hosts);
        fabric.reconcile(&gw, prepared).unwrap();
        fabric.settled().await.unwrap();
        fabric.mark_closed_for_test(&gw.id, &gw.id);

        fabric
            .require_destination(&gw.id, "https://tenant.public.example")
            .expect("closed manual tunnel must keep admitting unmapped DNS in require_destination");
        assert!(fabric
            .require_destination(&gw.id, "https://10.7.0.1")
            .unwrap_err()
            .contains(STOPPED));
        assert!(fabric
            .refresh_gateway_for_origin(
                &gw.id,
                Some("https://tenant.public.example"),
                LONG_WAIT,
                RefreshOwner::INGRESS_DIRECT,
            )
            .await
            .unwrap_err()
            .to_string()
            .contains(STOPPED));
    }

    #[tokio::test]
    async fn empty_protection_refuses_literal_ip_in_require_destination() {
        let mut gw = gateway();
        gw.id = "gw-empty-prot".into();
        gw.wireguard_public_key = Some("unenrolled-key".into());
        let fabric = fabric().await;
        let prepared = prepare(&gw);
        assert!(prepared.protection.is_empty());
        fabric.reconcile(&gw, prepared).unwrap();
        fabric.settled().await.unwrap();

        assert!(
            fabric
                .require_destination(&gw.id, "https://10.9.0.1")
                .is_err(),
            "configured row with empty protection must fail closed on literal IP"
        );
        assert!(
            fabric
                .require_destination(&gw.id, "https://tenant.public.example")
                .is_err(),
            "configured row with empty protection must fail closed on DNS host"
        );
    }

    #[tokio::test]
    async fn gateway_wide_failure_after_partial_answer_preserves_error_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let gw = enrolled_two_ingress_gateway("gw-fail-backoff", dir.path());
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        let p1_id = format!("{}/p1", gw.id);
        let p2_id = format!("{}/p2", gw.id);
        let owner_gw = RefreshOwner::test_owner(101);
        let owner_p1 = RefreshOwner::test_owner(102);

        let p1_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let p2_gate1 = Arc::new(tokio::sync::Semaphore::new(0));
        let p1_started = Arc::new(tokio::sync::Notify::new());
        let p2_started = Arc::new(tokio::sync::Notify::new());
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: Some(Arc::clone(&p1_started)),
                gate: Some(Arc::clone(&p1_gate)),
                result: Ok(()),
            },
        );
        push_script(
            &fabric,
            &p2_id,
            ScriptedRefreshStep {
                started: Some(Arc::clone(&p2_started)),
                gate: Some(Arc::clone(&p2_gate1)),
                result: Err("p2 first failure".into()),
            },
        );
        push_script(
            &fabric,
            &p2_id,
            ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Err("p2 second failure".into()),
            },
        );

        // Attempt 1 times out while both p1 and p2 are held -> owner_gw recorded in retry_claims.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(&gw.id, None, Duration::from_millis(80), owner_gw)
                .await,
            Err(RefreshError::TimedOut)
        );
        // A separate p1 owner also joins p1 and times out so we verify owner_gw's failure
        // does not disturb sibling claims.
        assert_eq!(
            fabric
                .refresh_gateway_for_origin(
                    &gw.id,
                    Some("https://a.p1.example.test"),
                    Duration::from_millis(20),
                    owner_p1,
                )
                .await,
            Err(RefreshError::TimedOut)
        );

        // Release p1 (Ok) and p2 (Err "p2 first failure").
        p1_gate.add_permits(1);
        p2_gate1.add_permits(1);
        wait_until("p1 and p2 answers settle", || {
            let policy = fabric.policy.lock().unwrap();
            let row = &policy.rows[&gw.id];
            row.routes[0]
                .refresh
                .as_ref()
                .and_then(InflightRefresh::answer)
                .is_some()
                && row.routes[1]
                    .refresh
                    .as_ref()
                    .and_then(InflightRefresh::answer)
                    .is_some()
        })
        .await;

        // Attempt 2 joins p1's Ok(()) and spawns a fresh p2 attempt which fails.
        let err = fabric
            .refresh_gateway_for_origin(&gw.id, None, LONG_WAIT, owner_gw)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("p2 second failure"));

        // Backoff wait for owner_gw must stay pending (no 0 ms spin on stale p1 Ok(())).
        assert!(
            tokio::time::timeout(
                Duration::from_millis(80),
                fabric.refresh_answered_for_origin(&gw.id, None, owner_gw),
            )
            .await
            .is_err(),
            "owner_gw must keep error backoff instead of waking immediately on stale p1"
        );
        // Sibling owner_p1's claim on p1 must remain intact and answer immediately.
        tokio::time::timeout(
            Duration::from_millis(80),
            fabric.refresh_answered_for_origin(&gw.id, Some("https://a.p1.example.test"), owner_p1),
        )
        .await
        .expect("sibling p1 claim must survive gateway-wide failure");
    }

    #[tokio::test]
    async fn dropped_targeted_refresh_releases_only_its_own_claim() {
        let dir = tempfile::tempdir().unwrap();
        let gw = enrolled_two_ingress_gateway("gw-drop-claim", dir.path());
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        let p1_id = format!("{}/p1", gw.id);
        let p1_origin = "https://a.p1.example.test";
        let owner_dropped = RefreshOwner::test_owner(201);
        let owner_survivor = RefreshOwner::test_owner(202);

        let started = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_script(
            &fabric,
            &p1_id,
            ScriptedRefreshStep {
                started: Some(Arc::clone(&started)),
                gate: Some(Arc::clone(&gate)),
                result: Ok(()),
            },
        );

        let mut dropped_task = {
            let fabric = Arc::clone(&fabric);
            let gw_id = gw.id.clone();
            tokio::spawn(async move {
                fabric
                    .refresh_gateway_for_origin(&gw_id, Some(p1_origin), LONG_WAIT, owner_dropped)
                    .await
            })
        };
        started.notified().await;

        let survivor_task = {
            let fabric = Arc::clone(&fabric);
            let gw_id = gw.id.clone();
            tokio::spawn(async move {
                fabric
                    .refresh_gateway_for_origin(&gw_id, Some(p1_origin), LONG_WAIT, owner_survivor)
                    .await
            })
        };
        wait_until("both owners claim p1", || {
            fabric.policy.lock().unwrap().rows[&gw.id].routes[0]
                .refresh
                .as_ref()
                .is_some_and(|r| r.active_claims.len() == 2)
        })
        .await;

        // Abort the first waiter mid-wait so ClaimGuard::drop runs.
        dropped_task.abort();
        let _ = (&mut dropped_task).await;
        wait_until("dropped owner released while survivor remains", || {
            fabric.policy.lock().unwrap().rows[&gw.id].routes[0]
                .refresh
                .as_ref()
                .is_some_and(|r| {
                    r.active_claims.len() == 1
                        && !r.is_claimed_by(owner_dropped)
                        && r.is_claimed_by(owner_survivor)
                })
        })
        .await;

        gate.add_permits(1);
        assert_eq!(survivor_task.await.unwrap(), Ok(()));
        assert_eq!(ingress_calls(&fabric, &p1_id), 1);
    }

    #[tokio::test]
    async fn route_change_is_none_for_unchanged_partial_ingress_refusal_and_policy_changed_on_edit()
    {
        let dir = tempfile::tempdir().unwrap();
        let gw = enrolled_two_ingress_gateway("gw-rc-partial", dir.path());
        let p1_id = format!("{}/p1", gw.id);
        let p2_id = format!("{}/p2", gw.id);

        let fabric = fabric().await;
        fabric
            .start_failures
            .lock()
            .unwrap()
            .insert(p2_id.clone(), "simulated stack init failure".into());
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        {
            let policy = fabric.policy.lock().unwrap();
            let row = &policy.rows[&gw.id];
            assert_eq!(row.routes.len(), 1);
            assert_eq!(row.routes[0].id, p1_id);
            assert_eq!(row.ingress_refusals.len(), 1);
            assert_eq!(row.ingress_refusals[0].id, p2_id);
            assert_eq!(row.desired.len(), 2);
            assert_eq!(row.desired[0].id, p1_id);
            assert_eq!(row.desired[1].id, p2_id);
        }

        // Identical config with p2 refused and p1 open -> None.
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::None
        );

        // Changing a refused ingress fingerprint -> PolicyChanged.
        let mut refused_fp_changed = gw.clone();
        refused_fp_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses[1]
            .endpoint = "127.0.0.1:99".into();
        assert!(prepare(&refused_fp_changed).configs.is_ok());
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&refused_fp_changed), true),
            RouteChange::PolicyChanged
        );

        // Changing a live ingress fingerprint -> PolicyChanged.
        let mut live_fp_changed = gw.clone();
        live_fp_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses[0]
            .endpoint = "127.0.0.1:98".into();
        assert!(prepare(&live_fp_changed).configs.is_ok());
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&live_fp_changed), true),
            RouteChange::PolicyChanged
        );

        // Reordering desired ingresses -> PolicyChanged.
        let mut order_changed = gw.clone();
        order_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses
            .reverse();
        assert!(prepare(&order_changed).configs.is_ok());
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&order_changed), true),
            RouteChange::PolicyChanged
        );

        // Changing desired ingress count -> PolicyChanged.
        let mut count_changed = gw.clone();
        count_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses
            .truncate(1);
        assert!(prepare(&count_changed).configs.is_ok());
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&count_changed), true),
            RouteChange::PolicyChanged
        );

        // Disabling the gateway -> PolicyChanged.
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), false),
            RouteChange::PolicyChanged
        );

        // Marking live p1 closed with identical desired routes -> RestartOnly.
        fabric.mark_closed_for_test(&gw.id, &p1_id);
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::RestartOnly
        );

        // deny() clears desired routes: disabled is None and re-enable is PolicyChanged.
        fabric.deny(&gw.id).unwrap();
        fabric.settled().await.unwrap();
        assert!(fabric.policy.lock().unwrap().rows[&gw.id]
            .desired
            .is_empty());
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), false),
            RouteChange::None
        );
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::PolicyChanged
        );
    }

    #[tokio::test]
    async fn route_change_is_none_for_unchanged_unsupported_capability_and_policy_changed_on_edit()
    {
        let dir = tempfile::tempdir().unwrap();
        let gw = enrolled_two_ingress_gateway("gw-rc-nocap", dir.path());

        let fabric = Fabric::bind().await.unwrap();
        fabric.set_capability(Err("WireGuard requires iOS 17".into()));
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        {
            let policy = fabric.policy.lock().unwrap();
            let row = &policy.rows[&gw.id];
            assert!(row.routes.is_empty());
            assert_eq!(
                row.gateway_refusal.as_deref(),
                Some("WireGuard requires iOS 17")
            );
            assert_eq!(row.desired.len(), 2);
        }

        // Identical config under capability refusal -> None.
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::None
        );

        // Changing a desired ingress fingerprint -> PolicyChanged.
        let mut fingerprint_changed = gw.clone();
        fingerprint_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses[0]
            .endpoint = "127.0.0.1:99".into();
        assert!(prepare(&fingerprint_changed).configs.is_ok());
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&fingerprint_changed), true),
            RouteChange::PolicyChanged
        );

        // Reordering desired ingresses -> PolicyChanged.
        let mut order_changed = gw.clone();
        order_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses
            .reverse();
        assert!(prepare(&order_changed).configs.is_ok());
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&order_changed), true),
            RouteChange::PolicyChanged
        );

        // Changing desired ingress count -> PolicyChanged.
        let mut count_changed = gw.clone();
        count_changed
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses
            .truncate(1);
        assert!(prepare(&count_changed).configs.is_ok());
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&count_changed), true),
            RouteChange::PolicyChanged
        );

        // Disabling the gateway while desired routes exist -> PolicyChanged.
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), false),
            RouteChange::PolicyChanged
        );
    }

    #[tokio::test]
    async fn route_change_detects_gateway_policy_fields_when_configs_err() {
        let dir = tempfile::tempdir().unwrap();
        let mut gw = enrolled_two_ingress_gateway("gw-rc-err-policy", dir.path());
        gw.wireguard_enrolled_key = Some("mismatched-enrolled-key".into());
        let initial_prepared = prepare(&gw);
        assert!(initial_prepared.configs.is_err());
        assert!(initial_prepared.configured);
        assert!(!initial_prepared.manual_no_hosts);

        let fabric = fabric().await;
        fabric.reconcile(&gw, initial_prepared).unwrap();
        fabric.settled().await.unwrap();

        {
            let policy = fabric.policy.lock().unwrap();
            let row = &policy.rows[&gw.id];
            assert!(row.routes.is_empty());
            assert!(row.desired.is_empty());
            assert!(row.gateway_refusal.is_some());
            assert!(row.configured);
            assert!(!row.manual_no_hosts);
        }

        // Unchanged gateway with invalid configs -> None.
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&gw), true),
            RouteChange::None
        );

        // Expanding retained protection while configs remain Err -> PolicyChanged.
        let mut protection_expanded = gw.clone();
        protection_expanded
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses[0]
            .hosts
            .push(crate::config::WireguardHost {
                name: "*.p3.example.test".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            });
        let expanded_prepared = prepare(&protection_expanded);
        assert!(expanded_prepared.configs.is_err());
        assert_eq!(
            fabric.route_change(&gw.id, &expanded_prepared, true),
            RouteChange::PolicyChanged
        );

        // Flipping configured from true to false with identical protection -> PolicyChanged.
        let mut unconfigured = gw.clone();
        unconfigured.wireguard = None;
        unconfigured.wireguard_enrollment = None;
        unconfigured.wireguard_public_key = None;
        unconfigured.wireguard_enrolled_key = None;
        let unconfigured_prepared = prepare(&unconfigured);
        assert!(!unconfigured_prepared.configured);
        assert_eq!(unconfigured_prepared.protection, gw.wireguard_protection);
        assert_eq!(
            fabric.route_change(&gw.id, &unconfigured_prepared, true),
            RouteChange::PolicyChanged
        );

        // Flipping manual_no_hosts from false to true with configs == Err and identical
        // protection and configured == true -> PolicyChanged.
        let mut manual_no_hosts = gw.clone();
        manual_no_hosts.wireguard = Some(dir.path().join("missing-manual.conf"));
        manual_no_hosts.wireguard_hosts.clear();
        manual_no_hosts.wireguard_enrollment = None;
        manual_no_hosts.wireguard_public_key = None;
        manual_no_hosts.wireguard_enrolled_key = None;
        let manual_no_hosts_prepared = prepare(&manual_no_hosts);
        assert!(manual_no_hosts_prepared.configs.is_err());
        assert!(manual_no_hosts_prepared.configured);
        assert!(manual_no_hosts_prepared.manual_no_hosts);
        assert_eq!(manual_no_hosts_prepared.protection, gw.wireguard_protection);
        assert_eq!(
            fabric.route_change(&gw.id, &manual_no_hosts_prepared, true),
            RouteChange::PolicyChanged
        );

        // After reconciling manual_no_hosts == true, adding a manual host flips
        // manual_no_hosts back to false while configs stay Err -> PolicyChanged.
        fabric
            .reconcile(&manual_no_hosts, manual_no_hosts_prepared)
            .unwrap();
        fabric.settled().await.unwrap();
        assert_eq!(
            fabric.route_change(&gw.id, &prepare(&manual_no_hosts), true),
            RouteChange::None
        );
        let mut manual_with_host = manual_no_hosts.clone();
        manual_with_host
            .wireguard_hosts
            .push(crate::config::WireguardHost {
                name: "*.p1.example.test".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            });
        let manual_with_host_prepared = prepare(&manual_with_host);
        assert!(manual_with_host_prepared.configs.is_err());
        assert!(manual_with_host_prepared.configured);
        assert!(!manual_with_host_prepared.manual_no_hosts);
        assert_eq!(
            manual_with_host_prepared.protection,
            manual_no_hosts.wireguard_protection
        );
        assert_eq!(
            fabric.route_change(&gw.id, &manual_with_host_prepared, true),
            RouteChange::PolicyChanged
        );
    }
}
