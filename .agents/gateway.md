# Gateway contributor guide

The [gateway](../gateway/design.md) publishes devservers behind sign-in. Its [Cargo workspace](../gateway/Cargo.toml) inherits the root toolchain but resolves its own lockfile. It consumes root tunnel crates and `chan-tls`. Keep the dependency direction so the chan binary stays independent of PostgreSQL and OAuth.

## Ownership

- [identity](../gateway/crates/identity/design.md) owns OAuth, sessions, PATs, the desktop API, credential issuance and the public SPA. [profile](../gateway/crates/profile/design.md) owns the user, devserver and grant tables.
- [devserver-control](../gateway/crates/devserver-control/design.md) is the singleton database-free controller. [devserver-control-proto](../gateway/crates/devserver-control-proto/README.md) defines its frames. [devserver-proxy](../gateway/crates/devserver-proxy/design.md) terminates tunnels and gates tenant origins without a database or SPA.
- [gateway-common](../gateway/crates/gateway-common/design.md) includes HTTP clients and Axum responses. Its shared `User` type is a superset. Consumers ignore unneeded fields. [admin](../gateway/crates/admin/design.md) is the operator CLI. [wireguard-agent](../gateway/crates/wireguard-agent/design.md) reconciles the node's kernel peers via `wg`, touching only peers it added.

Keep consumer instructions in crate READMEs. Update affected designs and protocol docs in the same commit as route, response shape, session or trust changes. See [terminology](../gateway/CONTEXT.md), [decisions](../gateway/docs/adr/), [writing rules](writing-rules.md), [installation](../gateway/README.md) and the [local stack](../gateway/docs/dev-setup.md).

## Build and test

Use the [root Makefile](../Makefile) on Linux. Dependency-resolving Cargo recipes require `--locked` so a stale `gateway/Cargo.lock` fails. Prepare `gateway/crates/identity/web/dist/` before compiling identity. Missing inputs can prevent embedding and an empty bundle yields a frontend-not-built banner. Iterate with `cd web && npm run dev -w @chan/profile`.

```sh
make gateway-spa
make gateway-fmt
make gateway-version-pin-check
make gateway-lint
make gateway-doc
make gateway-test
make gateway-build
```

Standalone lint, doc, test and build targets prepare the SPA unless the caller explicitly signals that it is ready. [Linux pre-push](skills/gate/SKILL.md) prepares it once, uses `GATEWAY_SPA_ALREADY_BUILT=1`, denies warnings on all-target clippy and rustdoc and compiles the release crate set with configurable flags. Lint requires the static deb pin and packaging isolation contracts.

[The inventory checker](../scripts/check-gateway-test-inventory.py) rejects overlapping or unclassified integration tests and reports PostgreSQL skips. The DB-free selection runs workspace libraries and binaries excluding devserver-proxy, all devserver-proxy tests, identity's `wireguard` and admin's `help_hides_tokens`.

[Gateway CI](../.github/workflows/gateway-ci.yml) has three jobs. The first runs static checks, SPA build and type check, fmt, clippy, docs and full locked tests on PostgreSQL 16. Packaging runs `python3 packaging/kube/test-manifests.py`, `packaging/compose/test-init.sh`, isolation and roles independently with a dedicated PostgreSQL 16 service. Containers runs `make docker-gateway-build`.

### Database tests

Use separate databases for the running services (`DATABASE_URL`) and PostgreSQL integration tests (`TEST_DATABASE_URL`). Each test creates a throwaway schema in an existing database. Use a UTF-8 locale because `lower()` under C or POSIX ctype folds only ASCII.

```sh
createdb --template=template0 --locale=C.UTF-8 chan_gateway
createdb --template=template0 --locale=C.UTF-8 chan_gateway_test
export TEST_DATABASE_URL=postgres://localhost/chan_gateway_test
cd gateway && cargo test --locked
```

Check teardown and [orphan recovery](../gateway/tests-shared/pg_reaper.rs). Profile and identity application pools cap at four connections each. Identity uses a separate migration pool. If a pool times out despite working TCP, check shared non-superuser slots and long-held connections.

### Packaging outside pre-push

- Run `make gateway-packaging-isolation-test` for postinst, packaging env, `configure.sh`, `check-database-ready.sh`, `generate-admission-keypair.py` or `packaging/sdme/chan-devserver-provision.sh` changes and before release. It checks real postinsts in all 120 orders of the five account packages with WireGuard at every position. Require scratch-root refusals before writes, generated env and output checks, readiness failures including bad versions, keypair helper checks and provisioning refusals.
- Run `make gateway-database-roles-test` locally **only via its disposable private-network sdme guest**. [The suite](../packaging/gateway/scripts/test-database-roles.sh) rewrites cluster-wide `chan_gateway_identity` and `chan_gateway_profile` roles. Never point it at host PostgreSQL. Require exact grants and denials in both directions for those roles and PUBLIC on schemas, tables, columns and sequences in `public` and `tower_sessions`. Only SQLSTATE 42501 proves denial. Require exit 0, no `FAIL` line, final `PASS` and guest removal. `make sdme-contract-check` tests the driver. The local `chan-psql` guest proves PostgreSQL 18. CI proves the deployed major, 16.

## Service contracts

- Compare bearer secrets, OAuth state and CSRF values in constant time with `subtle::ConstantTimeEq`. Verify signed artifacts through the designated signature verifier. Use typed `thiserror` variants and `IntoResponse` to map failures to precise statuses with generic public text. Keep detail in private tracing. Convert transport-independent client errors such as `ProfileError` via `From`. Reserve `anyhow` for startup.
- Bind SQL values with `.bind()` and `$N`. Interpolate only trusted constants. Resolve user, identity and email atomically through `POST /v1/users/upsert-by-identity` even on concurrent first login. Seed `'u' || substr(replace(uuid::text, '-', ''), 1, 12)`. Preserve it on sign-in. Enforce `MAX_USERNAME_EDITS` with compare-and-set in `update_username`.
- Store only the SHA-256 digest of `chan_pat_<unpadded base64url random bytes>`. Emit plaintext once. Maintain the [plaintext path inventory](../gateway/design.md#devserver-publication). Implement OAuth providers behind `Provider` in `identity/src/providers/` and wire `providers_from_vars`. Compare pending state before selecting the callback provider. Cycle session ID on login.
- Profile's `devserver_access(owner, devserver, caller)` admits the owner or a claimed [whole-devserver grant](../gateway/docs/adr/0001-devserver-is-the-sharing-unit.md), without roles. Unknown devserver and missing grant share one 404 shape. Identity checks before minting. The proxy verifies [Ed25519 entry credentials](../gateway/crates/gateway-common/src/devserver_gate.rs), canonical `aud` (lowercase host, default ports stripped) and `drv` binding. Never compare the subject with the cached owner. That would exclude grantees.
- Route by raw `Host`. The extractor can honor spoofed `X-Forwarded-Host`. Filter `HOP_BY_HOP_NAMES` and all `connection_listed_headers` on both legs. Strip inbound `Host`, `Cookie`, `Authorization` and `X-Chan-CSRF` before forwarding.
- Preserve admin's TTY table and equivalent `--json` on each command. Exit 0 for success, 1 for upstream/network errors, 2 for input errors and 3 for missing resources.

## Revocation

Keep the [classifier](../gateway/crates/gateway-common/src/token_revocation.rs), [outbox](../gateway/crates/profile/src/revocation.rs) and [tests](../gateway/crates/profile/tests/api/token_revocation.rs) aligned. Reserve durable jobs atomically with denial. Identity issues matching best-effort cuts after the update. Profile retries through devserver-control to a deadline. Measure follow-ups from the confirmed first cut.

- **Block or delete.** Change the user, revoke every PAT and reserve subject-wide work together. Run `kill_owner_tunnels` and `revoke_subject_sessions`.
- **Pure tunnel.** Reserve `kind = 'devserver'` and run `kill_tunnel` and `revoke_devserver_sessions` for that devserver. Drop all its owner and grantee sessions. Preserve sibling tunnels and sessions.
- **Sign-in only.** For `desktop.account`, `desktop.connect` or `mobile.account` reserve `kind = 'token'`. End only sessions opened with that token UUID across all owners. Preserve browser and UUID-less sessions and sibling tunnels. Repeat after 41 seconds.
- **Sign-in plus tunnel.** Reserve one token job with `devserver_id`. Cut token sessions and that devserver's tunnel and sessions. Follow up after 41 seconds and repeat at or after 150 seconds before settlement.
- **Fail closed.** Empty, null or unknown scopes require a subject cut, plus a devserver cut if `tunnel` is present. An invalid digest falls back to a subject cut.
- **Undelivered enrollment.** Identity soft-revokes a PAT on failed WireGuard enrollment before delivery without cuts.
- **Client give-back.** `DELETE /desktop/v1/token` and `DELETE /mobile/v1/token` audit `revoked_via_desktop` and `revoked_via_mobile`. An unused PAT needs no cut. For a used PAT set `give_back_pending = true`. Profile clears it atomically with reserving the corresponding job. Identity fires the immediate cut and a background sweeper recovers interrupted handoffs.

## Service-to-service bearers

Use `openssl rand -hex 32` for provisioned bearers. Follow each service template for accepted syntax and scope. Keep [migration credentials](../gateway/crates/identity/packaging/migrate.env) out of application roles.

- [Profile](../gateway/crates/profile/packaging/profile.env) accepts `PROFILE_AUTH_TOKEN` for service calls and also accepts `PROFILE_ADMIN_TOKEN` there. Evaluate both checks unconditionally. Identity uses the admin client only for durable policy and composite administration.
- [Identity](../gateway/crates/identity/packaging/identity.env) requires separate `IDENTITY_INTERNAL_TOKEN` for proxy `/internal/v1/tokens/validate`, with no profile fallback. Optional `IDENTITY_SESSION_INTERNAL_TOKEN` enables only `POST /internal/v1/sessions/whoami`. `IDENTITY_ADMIN_TOKEN` covers the operator tree. Optional `IDENTITY_ACCOUNT_ADMIN_TOKEN` covers only access revoke, profile delete and per-user devserver policy. Empty optional tokens disable their scopes.
- [Peer agents](../gateway/crates/wireguard-agent/packaging/wireguard-agent.env) share only `WIREGUARD_AGENT_TOKEN` for `GET /internal/v1/wireguard/peers`. Empty disables it. Keep session and agent tokens distinct from other identity bearers. Reuse fails startup. With enrollment enabled, unknown `?host=` outside `WIREGUARD_INGRESSES` returns 404. Valid hosts read the same peers. The token grants no token or session lookup.
- [Controller](../gateway/crates/devserver-control/packaging/devserver-control.env) accepts separate `DEVSERVER_OPERATOR_ADMIN_TOKENS`, `DEVSERVER_IDENTITY_ADMIN_TOKENS` and `DEVSERVER_PROFILE_ADMIN_TOKENS` lists on `/admin/v1/*` with one or two tokens during rotation. Reject cross-scope reuse. Services present only `DEVSERVER_IDENTITY_ADMIN_TOKEN` or `DEVSERVER_PROFILE_ADMIN_TOKEN`. See [admin destinations](../gateway/crates/admin/packaging/admin.env).
- [Proxy](../gateway/crates/devserver-proxy/packaging/devserver-proxy.env) presents `DEVSERVER_PROXY_TOKEN` for control sessions. Map IDs to tokens in `DEVSERVER_PROXY_CREDENTIALS`, at most two per ID during rotation. Give proxies no operator credentials.
- Only identity holds `DEVSERVER_ENTRY_SIGNING_KEY` and `DEVSERVER_ADMISSION_SIGNING_KEY`. Use one or two distinct Ed25519 public keys per verification ring. Proxies require `DEVSERVER_ENTRY_VERIFYING_KEYS`. Controller, proxies and identity require `DEVSERVER_ADMISSION_VERIFYING_KEYS`, including local verification of browser-bound admission artifacts in identity.
