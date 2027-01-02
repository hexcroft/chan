//! Address selection for authenticated calls to this host's devserver.

#[cfg(any(target_os = "linux", test))]
mod ownership;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

fn loopback_addr(addr: SocketAddr) -> SocketAddr {
    // A wildcard bind is reached on loopback.
    match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port()))
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::from((Ipv6Addr::LOCALHOST, addr.port()))
        }
        _ => addr,
    }
}

/// Try the preferred address, then the recorded port when it differs. Linux
/// requires every listener at the chosen address to belong to the caller.
/// macOS, FreeBSD and Windows cannot name socket owners with a small, sound
/// check, so they keep sending to the first address unverified.
pub(crate) fn resolve(addr: SocketAddr) -> anyhow::Result<SocketAddr> {
    let addr = loopback_addr(addr);
    #[cfg(target_os = "linux")]
    {
        let mut candidates = vec![addr];
        candidates.extend(
            crate::devserver::persisted::recorded_devserver_addr()
                .filter(|recorded| *recorded != addr),
        );
        Ok(ownership::callers_listener(&candidates)?)
    }
    #[cfg(not(target_os = "linux"))]
    Ok(addr)
}

/// Resolve `addr` without falling back to any other persisted port. On Linux,
/// verifies every listener at `addr` belongs to the caller. Used for graceful
/// daemon shutdown so an unreachable recorded address falls back to a freshly
/// corroborated terminate signal instead of stopping a different devserver
/// sharing the same home and bearer.
pub(crate) fn resolve_exact(addr: SocketAddr) -> anyhow::Result<SocketAddr> {
    let addr = loopback_addr(addr);
    #[cfg(target_os = "linux")]
    {
        Ok(ownership::callers_listener(&[addr])?)
    }
    #[cfg(not(target_os = "linux"))]
    Ok(addr)
}

/// Offline token rotation is safe only when every candidate has no listener;
/// a foreign listener or an unreadable table must leave the file unchanged.
#[cfg(target_os = "linux")]
pub(crate) fn no_listener(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ownership::Refusal>(),
        Some(ownership::Refusal::NoListener(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_addr_maps_wildcards_without_changing_port() {
        assert_eq!(
            loopback_addr("0.0.0.0:8787".parse().unwrap()),
            "127.0.0.1:8787".parse().unwrap()
        );
        assert_eq!(
            loopback_addr("[::]:9898".parse().unwrap()),
            "[::1]:9898".parse().unwrap()
        );
        assert_eq!(
            loopback_addr("127.0.0.1:8787".parse().unwrap()),
            "127.0.0.1:8787".parse().unwrap()
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn resolve_exact_preserves_target_port_without_fallback() {
        assert_eq!(
            resolve_exact("0.0.0.0:43210".parse().unwrap()).unwrap(),
            "127.0.0.1:43210".parse().unwrap()
        );
    }
}
