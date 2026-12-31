# Revoking a desktop's or phone's sign-in token drops every tunnel and session of its owner

Status: shipped in v0.140.0; closed at [v0.140.0](../../release/release-v0.140.0.md). Prior status: built and landed on local `main` at `d11261509` (merged from `010df0971`); accepted for v0.140.0 by the owner on 2026-12-09 as a row of its own beside [revoking one access token drops every tunnel and browser session of its owner](revoking-one-access-token-drops-every-tunnel-and-browser-session-of-its-owner.md). It ships in a gateway release.

## What is there now

Read on `main` at `818fcb0b8`; nothing was run.

- The desktop and the phone apps sign in to a gateway with an account token (`desktop.account`, `mobile.account`). New desktops ask for `desktop.account` alone; a shipped desktop may still hold a token that also carries `tunnel` (`gateway/crates/identity/src/desktop_authorize.rs:ALLOWED_SCOPES`).
- To open a devserver the app presents that token to `POST /desktop/v1/devserver/entry` or `POST /mobile/v1/devserver/entry` (`gateway/crates/identity/src/http.rs:client_devserver_entry`). Identity signs an assertion that names the caller, the owner, the devserver and the client type (`crates/chan-tunnel-proto/src/gateway_assertion.rs:Claims`), not the token, and the session devserver-control tracks for it names the viewer, the owner and the devserver (`gateway/crates/devserver-control-proto/src/lib.rs:BrowserSessionRow`), not the token either. A session lives at most an hour (`gateway/crates/devserver-proxy/src/config.rs:MAX_SESSION_LIFETIME_SECS`).
- Revoking such a token, by the owner in the profile page, by an operator, or by the app giving it back (`cut_given_back_token`, audited `revoked_via_desktop` or `revoked_via_mobile`), kills every tunnel the owner has and revokes every session the owner holds on any devserver (`first_cut`, and profile's durable `RevocationJob::Subject`). The comment on `cut_given_back_token` gives the reason: tunnels and sessions the token opened may still be live, and nothing records which ones.

So revoking a lost phone's token also ends the owner's sessions on the desktop and in the browser, and drops every devserver's tunnel until it redials.

## Desired contract

The rule the v0.139.0 row sets for devserver tokens, applied to sign-in tokens: revoking one credential ends what it opened and nothing else.

- Every session opened through a desktop or phone entry records the id of the token that opened it, from identity's signing through the proxy to devserver-control.
- Revoking or giving back a token that has no tunnel scope ends only the sessions recorded with its id: no tunnel is cut, and the owner's sessions on other clients stay.
- A token that carries both an account scope and `tunnel` gets both cuts: its own tunnel, by the v0.139.0 row's path, and the sessions recorded with its id.
- A session opened before the change records no token; a token revoke leaves it to end at its expiry, at most an hour later.
- `user revoke-access` and `user block` keep their present reach.

## Implementation boundaries

- Gateway workspace and the assertion crate: identity's entry signing, the assertion's claims (an optional field, so components one release apart still verify each other), devserver-proxy's session creation, devserver-control's session row and a session revoke by token, and profile's revocation outbox.
- No change to the desktop or phone apps: they present the same token to the same routes.

## Acceptance

1. One owner signed in on a desktop and on a phone, each with a session on the same devserver, whose tunnel is live: revoking the phone's token, by the profile page, by an operator and by a give-back, ends the phone's session only; the desktop's session and the tunnel stay, with no redial.
2. A token with both an account scope and `tunnel`: its revoke ends its own tunnel and its sessions, and nothing else.
3. The durable cut alone, with the first cut failed or skipped, gives the same result once it settles.
4. A session opened before the change survives a token revoke and ends at its expiry.

## Implementation and verification

Landed across the gateway workspace (`gateway-common`, `devserver-control-proto`, `devserver-control`, `devserver-proxy`, `identity`, `profile`), SQLx migration `0021_token_revocation.sql`, and gateway packaging (`EXPECTED_SQLX_MIGRATION=21` across all 10 pin sites plus rolling-upgrade docs), with zero root-workspace or desktop/mobile client changes:

- `devserver_gate::Claims` (v1) carries optional non-nil `token_id` on client entries (`None` on browser entries, keeping N-1 verification compatible); `devserver-control-proto::BrowserSessionRow` carries optional non-nil `token_id` while keeping it off public `BrowserSessionView`, and `SessionRevocation::Token` revokes by `(subject_user_id, token_id)` across all devserver owners under `AdminScope::{Operator, Identity, Profile}` with full-fleet confirmation.
- `devserver-proxy` tracks `(principal, token_id)` across sessions and extension bindings, rechecks entry expiry under lock with uniform 404 on late expiry, retains undrained cancelled tombstones against LRU eviction and expiry cleanup, and leaves browser sessions, sibling tokens, and legacy `token_id: None` sessions untouched by token-only cuts.
- Shared `classify_token_revocation` narrows only `{desktop.account, desktop.connect, mobile.account}` (and mixed `+ tunnel`) and fails closed on empty, null, unknown, or corrupt-hash inputs; `profile` reserves `kind = 'token'` jobs (41 s settlement, 150 s mixed settlement, account-delete deferral/wakeup), clears `api_tokens.give_back_pending` atomically across direct revokes and its 1 s rotating-cursor `SKIP LOCKED` sweeper, and gates the extended JSON cut response behind strict single-header `X-Chan-Token-Cut: 1`.
- Verified with warnings-denied gateway fmt/clippy/doc/build/tests (649 passed, 0 failed, 1 existing ignored), 19 isolated mutations plus 12 independent security mutations killed by assertion, `make gateway-packaging-isolation-test`, Kubernetes/Compose manifest checks, `make shell-check`, PostgreSQL 18.6 `make gateway-database-roles-test` (68 privileges / 30 objects), live PostgreSQL 18.6 `0020 -> 0021` upgrade preserving legacy rows with 18 expected constraint rejections, and all 11 PostgreSQL 18.6 integration test targets (`317/317` passed, `0` failed, `0` ignored, including `profile-api` `106/106` with all 5 `token_revocation` cases and `identity-tokens` `22/22`). PostgreSQL 16 stays covered by Gateway CI.
