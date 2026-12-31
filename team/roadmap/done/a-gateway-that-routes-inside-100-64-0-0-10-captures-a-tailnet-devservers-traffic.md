# A gateway that routes inside 100.64.0.0/10 captures a tailnet devserver's traffic

Status: shipped in v0.140.0; closed at [v0.140.0](../../release/release-v0.140.0.md). Prior status: built and landed on local `main` at `c56166dc6` (`4ebaf3bfe`) on 2026-12-31. `packaging/gateway/scripts/configure.sh` now emits a non-fatal warning on stderr whenever an existing replaced or newly configured `WIREGUARD_POOL_V4` or `WIREGUARD_ALLOWED_IPS` entry overlaps Tailscale's `100.64.0.0/10` range (covering exact matches, sub-CIDRs, supernets, non-strict host bits, mixed IPv4/IPv6 lists, and clean adjacent boundaries), verified by `packaging/gateway/scripts/test-packaging-isolation.sh` (`make shell-check`, `make gateway-version-pin-check`, `make gateway-packaging-isolation-test` green). The consequence and retained post-disconnect protection are documented in `gateway/README.md` and `mobile/design.md`. Earlier history: accepted for v0.138.0 on 2026-12-04, carried through v0.139.0 to v0.140.0 on 2026-12-09.

## What is asked

A person who runs a self-hosted gateway and also reaches devservers over Tailscale is warned when the gateway's WireGuard pool or routed addresses overlap Tailscale's 100.64.0.0/10, and the docs say what happens.

## What exists today, by reading

- On the phones all non-loopback traffic goes through the loopback proxy, which routes by destination (`mobile/common/src/wireguard.rs`, `crates/chan-wireguard/src/proxy.rs`). A direct devserver whose address falls inside a connected gateway's routed addresses travels that gateway's tunnel instead of Tailscale, and retained protection denies it after the gateway stops.
- With this round's direct rule a phone reaches a devserver over https on another machine; the form's hint is Tailscale's `.ts.net` name, which resolves into 100.64.0.0/10. What a gateway routes through its tunnel is operator-configured: `WIREGUARD_ALLOWED_IPS` (the README's example is `10.7.0.1/32`), with addresses from `WIREGUARD_POOL_V4` (example 10.7.0.0/24). An operator who lists a range inside 100.64.0.0/10 captures the tailnet's traffic, and nothing warns about it.
- Read from module docs; the route was not traced on a device.

## Acceptance

- The gateway's configure step warns when a pool or routed CIDR overlaps 100.64.0.0/10; the gateway and phone docs state the consequence. Optionally, a device reading of the proxy's route log for a direct poll with an overlapping gateway connected.
