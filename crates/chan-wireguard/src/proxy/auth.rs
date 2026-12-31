//! Per-instance authentication for mobile clients and the WebView cache.
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use hyper::body::{Body, Frame, SizeHint};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Version};
use parking_lot::Mutex;
use ring::rand::SystemRandom;
use subtle::ConstantTimeEq;
use tokio::sync::Notify;

use super::{connection_tokens, empty, probe_nonce, strip_hop_by_hop, ResponseBody};

const USER: &str = "chan";
const START: &str = "/.well-known/chan-proxy-start/";
const CHECK: &str = "/.well-known/chan-proxy-check/";

/// Credentials scoped to one authenticated loopback listener. Keep this
/// handle in native code and never put its secrets in URLs or diagnostics.
#[derive(Clone)]
pub struct ProxyClient {
    address: SocketAddr,
    auth: Arc<Authentication>,
}

impl fmt::Debug for ProxyClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyClient")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl ProxyClient {
    pub(super) fn new(address: SocketAddr, auth: Arc<Authentication>) -> Self {
        Self { address, auth }
    }

    /// The only endpoint to which this credential may be sent.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Username for a platform's explicit proxy configuration.
    pub fn username(&self) -> &str {
        USER
    }

    /// Secret for the platform's proxy configuration.
    pub fn password(&self) -> &str {
        &self.auth.password
    }

    /// Complete Basic value for the outer proxy request only.
    pub fn authorization(&self) -> &str {
        &self.auth.header
    }

    /// Arm one local GET. A primer must first encounter a challenge, while
    /// a cache check has to authenticate on the first try.
    pub fn begin_webview_proof(&self, prime: bool) -> io::Result<WebViewProof> {
        let nonce = URL_SAFE_NO_PAD.encode(probe_nonce(&SystemRandom::new())?);
        let prefix = if prime { START } else { CHECK };
        let url = format!("http://localhost:{}{prefix}{nonce}", self.address.port());
        let mut slot = self.auth.slot.lock();
        if slot.as_ref().is_some_and(Attempt::live) {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        *slot = Some(Attempt {
            url: url.clone(),
            phase: if prime { Phase::Armed } else { Phase::Checking },
            released: false,
            started: Instant::now(),
        });
        Ok(WebViewProof {
            client: self.clone(),
            url,
        })
    }

    /// Wait for a missing credential outside the two local proof requests.
    /// Coalesced notifications are only hints to check the WebView cache.
    pub async fn wait_for_auth_miss(&self) {
        self.auth.missed.notified().await;
        let count = self.auth.failures.swap(0, Ordering::Relaxed);
        tracing::debug!(count, "proxy authentication refusals");
    }
}

#[derive(PartialEq, Eq)]
enum Phase {
    Checking,
    Missed,
    Armed,
    Challenged,
    Consumed,
}

struct Attempt {
    url: String,
    phase: Phase,
    released: bool,
    started: Instant,
}

impl Attempt {
    fn live(&self) -> bool {
        self.started.elapsed() < Duration::from_secs(10)
    }

    fn matches(&self, url: &str) -> bool {
        self.live() && bool::from(self.url.as_bytes().ct_eq(url.as_bytes()))
    }
}

/// One disposable WebView's local proof. Dropping it cancels the attempt.
pub struct WebViewProof {
    client: ProxyClient,
    url: String,
}

impl fmt::Debug for WebViewProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebViewProof").finish_non_exhaustive()
    }
}

impl WebViewProof {
    /// Absolute URL to load only in the isolated native WebView.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The proxy saw the exact unauthenticated GET for this primer.
    pub fn challenged(&self) -> bool {
        self.in_phase(Phase::Challenged)
    }

    /// Release the password once to the native callback for this primer.
    pub fn challenge_password(&self, url: &str) -> Option<&str> {
        if !bool::from(self.url.as_bytes().ct_eq(url.as_bytes())) {
            return None;
        }
        let mut slot = self.client.auth.slot.lock();
        let attempt = slot.as_mut()?;
        if !attempt.matches(&self.url) || attempt.phase != Phase::Challenged || attempt.released {
            return None;
        }
        attempt.released = true;
        Some(self.client.password())
    }

    /// The proxy accepted the expected authenticated GET.
    pub fn confirmed(&self) -> bool {
        self.in_phase(Phase::Consumed)
    }

    fn in_phase(&self, phase: Phase) -> bool {
        self.client
            .auth
            .slot
            .lock()
            .as_ref()
            .is_some_and(|s| s.matches(&self.url) && s.phase == phase)
    }
}

impl Drop for WebViewProof {
    fn drop(&mut self) {
        let mut slot = self.client.auth.slot.lock();
        if slot.as_ref().is_some_and(|s| s.url == self.url) {
            *slot = None;
        }
    }
}

pub(super) struct Authentication {
    password: String,
    header: String,
    slot: Mutex<Option<Attempt>>,
    missed: Notify,
    failures: AtomicU64,
}

impl Authentication {
    pub(super) fn new() -> io::Result<Self> {
        let password = URL_SAFE_NO_PAD.encode(probe_nonce(&SystemRandom::new())?);
        let payload = STANDARD.encode(format!("{USER}:{password}"));
        Ok(Self {
            password,
            header: format!("Basic {payload}"),
            slot: Mutex::new(None),
            missed: Notify::new(),
            failures: AtomicU64::new(0),
        })
    }

    fn valid(&self, value: &HeaderValue) -> bool {
        let bytes = value.as_bytes();
        bytes.len() == 70
            && bytes[..6].eq_ignore_ascii_case(b"Basic ")
            && bool::from(bytes[6..].ct_eq(&self.header.as_bytes()[6..]))
    }

    /// None admits an ordinary request. Missing auth is indistinguishable
    /// on the wire whether or not a local challenge slot exists.
    pub(super) fn admit<B>(
        &self,
        request: &Request<B>,
        local: SocketAddr,
    ) -> Option<Response<ResponseBody>> {
        let mut fields = request
            .headers()
            .get_all(header::PROXY_AUTHORIZATION)
            .iter();
        let field = fields.next();
        if field.is_none() {
            if !self.proof_request(request, local, false) {
                self.failures.fetch_add(1, Ordering::Relaxed);
                self.missed.notify_one();
            }
            return Some(reply(StatusCode::PROXY_AUTHENTICATION_REQUIRED));
        }
        if fields.next().is_some() || !field.is_some_and(|value| self.valid(value)) {
            self.failures.fetch_add(1, Ordering::Relaxed);
            return Some(reply(StatusCode::FORBIDDEN));
        }
        if self.proof_request(request, local, true) {
            return Some(reply(StatusCode::OK));
        }
        None
    }

    fn proof_request<B>(
        &self,
        request: &Request<B>,
        local: SocketAddr,
        authenticated: bool,
    ) -> bool {
        let path = request.uri().path();
        if !path.starts_with(START) && !path.starts_with(CHECK) {
            return false;
        }
        let headers = request.headers();
        let host = format!("localhost:{}", local.port());
        if request.method() != Method::GET
            || request.version() != Version::HTTP_11
            || request.uri().query().is_some()
            || headers.get_all(header::HOST).iter().count() != 1
            || headers
                .get(header::HOST)
                .is_none_or(|h| h.as_bytes() != host.as_bytes())
            || headers.get_all(header::CONTENT_LENGTH).iter().count() > 1
            || headers
                .get(header::CONTENT_LENGTH)
                .is_some_and(|v| v.as_bytes() != b"0")
            || headers.contains_key(header::TRANSFER_ENCODING)
            || headers.contains_key(header::UPGRADE)
            || connection_tokens(headers).any(|v| v.eq_ignore_ascii_case("upgrade"))
        {
            return false;
        }
        let url = request.uri().to_string();
        let mut slot = self.slot.lock();
        let Some(attempt) = slot.as_mut().filter(|s| s.matches(&url)) else {
            return false;
        };
        attempt.phase = match (&attempt.phase, authenticated) {
            (Phase::Armed, false) => Phase::Challenged,
            (Phase::Checking, false) => Phase::Missed,
            (Phase::Challenged | Phase::Checking, true) => Phase::Consumed,
            _ => return !authenticated,
        };
        true
    }
}

fn reply(status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(empty());
    *response.status_mut() = status;
    let h = response.headers_mut();
    h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::CONNECTION, HeaderValue::from_static("close"));
    if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        h.insert(
            header::PROXY_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"chan-proxy\""),
        );
    }
    response
}

/// Trailers arrive after the initial header map has already been sanitized.
pub(super) struct FilterTrailers<B>(pub(super) B);

impl<B: Body + Unpin> Body for FilterTrailers<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut frame = std::task::ready!(Pin::new(&mut self.0).poll_frame(cx));
        if let Some(Ok(frame)) = &mut frame {
            if let Some(trailers) = frame.trailers_mut() {
                strip_hop_by_hop(trailers, false);
            }
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, Empty};
    use hyper::body::Bytes;
    use hyper::HeaderMap;

    #[test]
    fn primer_releases_its_password_once_and_does_not_count_as_a_miss() {
        let addr = "127.0.0.1:8080".parse().unwrap();
        let client = ProxyClient::new(addr, Arc::new(Authentication::new().unwrap()));
        let proof = client.begin_webview_proof(true).unwrap();
        let url = proof.url();
        let debug = format!("{proof:?}");
        assert!(!debug.contains(url.rsplit('/').next().unwrap()));
        assert!(!debug.contains(client.password()) && !debug.contains(client.authorization()));
        let request = Request::get(url)
            .header(header::HOST, "localhost:8080")
            .body(())
            .unwrap();
        assert!(proof.challenge_password(url).is_none());
        assert_eq!(
            client.auth.admit(&request, addr).unwrap().status(),
            StatusCode::PROXY_AUTHENTICATION_REQUIRED
        );
        assert!(proof.challenge_password("http://localhost:8080/").is_none());
        assert!(proof.challenge_password(url) == Some(client.password()));
        assert!(proof.challenge_password(url).is_none());
        assert!(proof.challenged());
        assert_eq!(client.auth.failures.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn trailer_frames_keep_end_to_end_fields_only() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::PROXY_AUTHORIZATION,
            HeaderValue::from_static("secret"),
        );
        headers.insert(
            header::PROXY_AUTHENTICATE,
            HeaderValue::from_static("challenge"),
        );
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("origin"));
        headers.insert(header::CONNECTION, HeaderValue::from_static("X-Hop"));
        headers.insert("x-hop", HeaderValue::from_static("local"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert("x-end", HeaderValue::from_static("value"));
        let body = Empty::<Bytes>::new().with_trailers(std::future::ready(Some(Ok(headers))));
        let result = FilterTrailers(body).collect().await.unwrap();
        let trailers = result.trailers().unwrap();
        assert_eq!(trailers.len(), 2);
        assert_eq!(trailers[header::AUTHORIZATION], "origin");
        assert_eq!(trailers["x-end"], "value");
    }
}
