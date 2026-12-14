# The phone's direct devserver token sits in the config file in clear

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0. Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140"). Moved back to v0.139.0 by the owner on 2026-12-13, not started ("yes the 2 items you suggested: The phone navigation filter and direct token storage").

## What is asked

A direct devserver's bearer token is kept in the iOS Keychain or the Android Keystore, as the gateway PATs are, not in the app's config file.

## What exists today, by reading

- A devserver saved by address keeps its token in the phone app's config file (`mobile/common/src/config.rs`), in clear. Gateway PATs already live in the Keychain or Keystore.
- With direct connect (this round), that token is a live credential on the phone: it opens the devserver's workspaces and terminals.
- The devserver replaces its token at a cold start once it is 30 days old, and on `chan devserver rotate-token`, and the phone then holds a dead one. The phone lane's branch (`v0138/phone-landed`) names a rejected token at connect and with a launcher notice; the storage is this row.

## Acceptance

- Saving a direct row writes its token to the platform store and nothing secret to the config file; edit, clear and delete reach the store; an upgrade from a config-file token moves it once. Read on both platforms.

## Landed

Landed on `main` at `466021355` (changes `c9174d498`, `89e449e7c`, `8aa4abf37`). Direct devserver bearer tokens live in the platform credential store (iOS Keychain / Android Keystore) through `mobile/common/src/auth.rs` under account keys `direct:<row id>`, strictly disjoint from `gateway:<origin>` PAT keys, and `config.json` records only the non-secret `token_stored` boolean while stripping `?t=` from stored URLs (matching WHATWG query decoding including `%74`, empty `t=`, `#frag?t=`, and embedded `\t`/`\r`/`\n`) and redacting tokens from `Devserver::Debug`, `StoredPat::Debug`, and URL error paths. `boot.rs` runs an idempotent one-time migration (`migrate_direct_tokens`) on startup before any read or connect, preserving an already-stored entry and keeping failed rows intact for retry. `DevserverConfigRegistry` (`add`, `update`, `remove`) and `connect_direct_devserver_inner` (`direct_devserver_target`) serialize token mutations and atomic `(url, token)` reads under a shared `writes` mutex with strict `native_policy_lock -> writes -> store` ordering (dropping `store` before platform I/O and dropping `writes` before network I/O, while `list` takes neither `writes` nor platform I/O), failing closed on pre-publication or unreadable-readback origin-move save failures and refusing row deletion if platform clear fails. Verified with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, sentinel `cargo test -p chan-mobile --lib` and `cargo test -p chan-android --all-targets`, Android `cargo check --target x86_64-linux-android`, and a live Android API 35 Keystore upgrade/edit/clear/delete/add proof (`rc_emu=0`, zero leaked secrets); iOS Keychain upgrade and CRUD readings stay for the macOS readings document on the release candidate.

Next: closed.
