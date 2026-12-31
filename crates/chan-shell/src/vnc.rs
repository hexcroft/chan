//! VNC URI parsing and target validation shared by the `cs` client and
//! `chan-server`.
//!
//! `vnc://` follows RFC 7869: the port is always an explicit TCP port
//! (default 5900), never an X11 display-number shorthand. `vnc+unix://`
//! addresses a local Unix domain socket (for example QEMU `-vnc unix:...`).
//! Embedded credentials (`user:pass@`) are refused so passwords never land in
//! shell history, server logs, URL hashes, or saved window layouts.

use std::fmt;
use std::net::Ipv6Addr;

use serde::{Deserialize, Serialize};

/// URI prefix for TCP VNC targets (`vnc://host[:port]`).
pub const VNC_URI_PREFIX: &str = "vnc://";
/// URI prefix for Unix domain socket VNC targets (`vnc+unix:///path`).
pub const VNC_UNIX_URI_PREFIX: &str = "vnc+unix://";
/// Default TCP port for `vnc://` URIs without an explicit port (RFC 7869).
pub const DEFAULT_VNC_PORT: u16 = 5900;

/// Maximum host length permitted in a TCP VNC target.
const MAX_HOST_LEN: usize = 255;

/// Validated VNC destination carried on the control wire, window commands,
/// and `/api/vnc/ws` bridge requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VncTarget {
    Tcp { host: String, port: u16 },
    Unix { path: String },
}

impl VncTarget {
    /// Re-validate a target decoded from an untrusted wire payload or query.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Tcp { host, port } => {
                validate_vnc_tcp_host(host)?;
                if *port == 0 {
                    return Err("VNC port must be between 1 and 65535".into());
                }
                Ok(())
            }
            Self::Unix { path } => validate_vnc_unix_path(path),
        }
    }

    /// Human-readable target label without scheme (`127.0.0.1:5900`,
    /// `[::1]:5901`, or `/tmp/qemu.sock`).
    pub fn display_label(&self) -> String {
        match self {
            Self::Tcp { host, port } => {
                if host.contains(':') {
                    format!("[{host}]:{port}")
                } else {
                    format!("{host}:{port}")
                }
            }
            Self::Unix { path } => path.clone(),
        }
    }

    /// Canonical URI form (`vnc://host:port` or `vnc+unix:///path`).
    pub fn to_uri(&self) -> String {
        match self {
            Self::Tcp { .. } => format!("{VNC_URI_PREFIX}{}", self.display_label()),
            Self::Unix { path } => format!("{VNC_UNIX_URI_PREFIX}{path}"),
        }
    }
}

impl fmt::Display for VncTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_label())
    }
}

/// Whether `input` starts with a recognized VNC URI scheme (`vnc://` or
/// `vnc+unix://`, matched ASCII case-insensitively).
pub fn is_vnc_uri(input: &str) -> bool {
    let trimmed = input.trim();
    strip_scheme_ci(trimmed, VNC_URI_PREFIX).is_some()
        || strip_scheme_ci(trimmed, VNC_UNIX_URI_PREFIX).is_some()
}

/// Parse a `vnc://` or `vnc+unix://` URI into a validated [`VncTarget`].
///
/// `vnc+unix://` paths must be absolute (start with `/`); CLI callers that
/// accept relative socket paths resolve them before calling this parser or use
/// [`parse_vnc_uri_resolving_unix`].
pub fn parse_vnc_uri(input: &str) -> Result<VncTarget, String> {
    parse_vnc_uri_resolving_unix(input, |path| Ok(path.to_owned()))
}

/// Parse a VNC URI, allowing `resolve_unix` to turn a relative `vnc+unix://`
/// socket path into an absolute path before final validation.
pub fn parse_vnc_uri_resolving_unix<F>(input: &str, resolve_unix: F) -> Result<VncTarget, String>
where
    F: FnOnce(&str) -> Result<String, String>,
{
    let trimmed = input.trim();
    if let Some(rest) = strip_scheme_ci(trimmed, VNC_URI_PREFIX) {
        return parse_tcp_authority(rest);
    }
    if let Some(rest) = strip_scheme_ci(trimmed, VNC_UNIX_URI_PREFIX) {
        if rest.is_empty() {
            return Err("vnc+unix:// URI requires a socket path".into());
        }
        if rest.contains('?') || rest.contains('#') {
            return Err("vnc+unix:// URI must not include a query string or fragment".into());
        }
        if rest.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
            return Err("vnc+unix:// path contains invalid control characters".into());
        }
        let resolved = if rest.starts_with('/') {
            rest.to_owned()
        } else {
            resolve_unix(rest)?
        };
        validate_vnc_unix_path(&resolved)?;
        return Ok(VncTarget::Unix { path: resolved });
    }
    Err("VNC target must start with vnc:// or vnc+unix://".into())
}

/// Validate a TCP host component (hostname, IPv4 literal, or unbracketed IPv6
/// literal).
pub fn validate_vnc_tcp_host(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("VNC host is required".into());
    }
    if host.len() > MAX_HOST_LEN {
        return Err(format!("VNC host exceeds {MAX_HOST_LEN} bytes"));
    }
    if host.contains('@') {
        return Err(
            "VNC URIs must not include credentials; enter passwords in the VNC tab prompt instead"
                .into(),
        );
    }
    if host.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("VNC host contains whitespace or control characters".into());
    }
    if host.contains(':') {
        host.parse::<Ipv6Addr>()
            .map_err(|_| format!("invalid IPv6 VNC host {host:?}"))?;
        return Ok(());
    }
    if host
        .bytes()
        .any(|b| !matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_'))
        || host
            .strip_suffix('.')
            .unwrap_or(host)
            .split('.')
            .any(|label| {
                label.starts_with('-')
                    || label.ends_with('-')
                    || !label.bytes().any(|b| b.is_ascii_alphanumeric())
            })
    {
        return Err(format!("invalid VNC host {host:?}"));
    }
    Ok(())
}

/// Validate an absolute Unix domain socket path.
pub fn validate_vnc_unix_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("Unix socket VNC path is required".into());
    }
    if path.split('/').any(|part| part == "..") || path.ends_with("/.") {
        return Err(
            "Unix socket VNC path must not traverse parent directories or end in /.".into(),
        );
    }
    if !path.starts_with('/') {
        return Err("Unix socket VNC path must be absolute (start with /)".into());
    }
    if path == "/" || path.ends_with('/') {
        return Err("Unix socket VNC path must name a socket file, not a directory".into());
    }
    if path.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err("Unix socket VNC path contains invalid control characters".into());
    }
    // Use the native sockaddr_un limit including its terminating byte. A
    // non-Unix client can still describe a target for a Linux server.
    #[cfg(unix)]
    std::os::unix::net::SocketAddr::from_pathname(path)
        .map_err(|_| "Unix socket VNC path exceeds the system limit".to_owned())?;
    #[cfg(not(unix))]
    if path.len() > 107 {
        return Err("Unix socket VNC path exceeds 107 bytes".into());
    }
    Ok(())
}

fn parse_tcp_authority(rest: &str) -> Result<VncTarget, String> {
    if rest.is_empty() {
        return Err("vnc:// URI requires a host (for example vnc://127.0.0.1:5900)".into());
    }
    if rest.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("vnc:// URI contains whitespace or control characters".into());
    }
    if rest.contains('?') || rest.contains('#') {
        return Err("vnc:// URI must not include a query string or fragment".into());
    }
    let authority = match rest.strip_suffix('/') {
        Some(stripped) => stripped,
        None => rest,
    };
    if authority.contains('/') {
        return Err("vnc:// URI must not include a path; use vnc+unix:///path for sockets".into());
    }
    if authority.contains('@') {
        return Err(
            "VNC URIs must not include credentials; enter passwords in the VNC tab prompt instead"
                .into(),
        );
    }

    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err("unclosed IPv6 bracket in vnc:// URI".into());
        };
        if ipv6.is_empty() {
            return Err("empty IPv6 address in vnc:// URI".into());
        }
        ipv6.parse::<Ipv6Addr>()
            .map_err(|_| format!("invalid IPv6 address [{ipv6}] in vnc:// URI"))?;
        let port = if tail.is_empty() {
            DEFAULT_VNC_PORT
        } else if let Some(port_str) = tail.strip_prefix(':') {
            parse_port(port_str)?
        } else {
            return Err(format!("unexpected trailing text {tail:?} in vnc:// URI"));
        };
        (ipv6.to_owned(), port)
    } else if authority.matches(':').count() > 1 {
        return Err("wrap IPv6 VNC hosts in brackets, for example vnc://[::1]:5900".into());
    } else if let Some((host, port_str)) = authority.split_once(':') {
        validate_vnc_tcp_host(host)?;
        let port = parse_port(port_str)?;
        (host.to_owned(), port)
    } else {
        validate_vnc_tcp_host(authority)?;
        (authority.to_owned(), DEFAULT_VNC_PORT)
    };

    Ok(VncTarget::Tcp { host, port })
}

fn parse_port(port_str: &str) -> Result<u16, String> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid VNC port {port_str:?}; expected a TCP port between 1 and 65535"
        ));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        format!("invalid VNC port {port_str:?}; expected a TCP port between 1 and 65535")
    })?;
    if port == 0 {
        return Err("VNC port must be between 1 and 65535".into());
    }
    Ok(port)
}

fn strip_scheme_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &input[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_uri_defaults_port_and_keeps_explicit_ports_verbatim() {
        assert_eq!(
            parse_vnc_uri("vnc://localhost").unwrap(),
            VncTarget::Tcp {
                host: "localhost".into(),
                port: 5900,
            }
        );
        assert_eq!(
            parse_vnc_uri("VNC://127.0.0.1:5901").unwrap(),
            VncTarget::Tcp {
                host: "127.0.0.1".into(),
                port: 5901,
            }
        );
        // No display-number shorthand: port 1 stays port 1.
        assert_eq!(
            parse_vnc_uri("vnc://127.0.0.1:1").unwrap(),
            VncTarget::Tcp {
                host: "127.0.0.1".into(),
                port: 1,
            }
        );
        assert_eq!(
            parse_vnc_uri("vnc://[::1]:5902/").unwrap(),
            VncTarget::Tcp {
                host: "::1".into(),
                port: 5902,
            }
        );
        assert_eq!(
            parse_vnc_uri("vnc://[::1]").unwrap(),
            VncTarget::Tcp {
                host: "::1".into(),
                port: 5900,
            }
        );
    }

    #[test]
    fn unix_socket_uri_parses_absolute_and_resolves_relative_when_supplied() {
        assert_eq!(
            parse_vnc_uri("vnc+unix:///tmp/qemu.sock").unwrap(),
            VncTarget::Unix {
                path: "/tmp/qemu.sock".into(),
            }
        );
        assert_eq!(
            parse_vnc_uri_resolving_unix("vnc+unix://./vm.sock", |rel| Ok(format!(
                "/work/{}",
                rel.trim_start_matches("./")
            )))
            .unwrap(),
            VncTarget::Unix {
                path: "/work/vm.sock".into(),
            }
        );
        assert!(parse_vnc_uri("vnc+unix://relative.sock").is_err());
        assert!(parse_vnc_uri("vnc+unix:///tmp/dir/").is_err());
    }

    #[test]
    fn refuses_credentials_port_zero_and_malformed_uris() {
        for bad in [
            "vnc://",
            "vnc://.",
            "vnc://..",
            "vnc://-",
            "vnc://_",
            "vnc://x..y",
            "vnc://-bad.host",
            "vnc://bad-.host",
            "vnc+unix:///tmp/../sock",
            "vnc://user:secret@127.0.0.1:5900",
            "vnc://:secret@127.0.0.1:5900",
            "vnc://127.0.0.1:0",
            "vnc://127.0.0.1:70000",
            "vnc://127.0.0.1:abc",
            "vnc://127.0.0.1:5900/path",
            "vnc://127.0.0.1:5900?x=1",
            "vnc://::1:5900",
            "vnc://[::1",
            "vnc+unix://",
            "vnc+unix:///tmp/a.sock?x=1",
            "http://127.0.0.1:5900",
        ] {
            assert!(parse_vnc_uri(bad).is_err(), "expected refusal for {bad:?}");
        }
    }

    #[test]
    fn unix_path_checks_encoded_bytes() {
        assert!(validate_vnc_unix_path(&format!("/{}", "\u{00e9}".repeat(51))).is_ok());
        assert!(validate_vnc_unix_path(&format!("/{}", "\u{00e9}".repeat(54))).is_err());
    }

    #[test]
    fn display_and_uri_round_trip() {
        let tcp = VncTarget::Tcp {
            host: "::1".into(),
            port: 5901,
        };
        assert_eq!(tcp.display_label(), "[::1]:5901");
        assert_eq!(tcp.to_uri(), "vnc://[::1]:5901");
        assert_eq!(parse_vnc_uri(&tcp.to_uri()).unwrap(), tcp);

        let unix = VncTarget::Unix {
            path: "/run/qemu/vm.sock".into(),
        };
        assert_eq!(unix.display_label(), "/run/qemu/vm.sock");
        assert_eq!(unix.to_uri(), "vnc+unix:///run/qemu/vm.sock");
        assert_eq!(parse_vnc_uri(&unix.to_uri()).unwrap(), unix);
    }
}
