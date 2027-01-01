# Desktop signing and release artifacts

Use the [desktop guide](desktop.md) for unsigned package checks and the [release procedure](skills/release/SKILL.md) for publication. The [full release workflow](../.github/workflows/release.yml) and [desktop rehearsal](../.github/workflows/release-desktop.yml) declare their required secret names. Keep private keys and credential values outside the repository, chat, journals and logs.

## Apple Developer ID

[tauri.conf.json](../desktop/src-tauri/tauri.conf.json) sets `bundle.macOS.signingIdentity` to `Developer ID Application: Hexcroft Ltd (VRU9BJ9R6G)`. The iOS Tauri config, XcodeGen project and generated project use the same team. Verify account and provisioning access independently. Leave `providerShortName` unset unless provider selection requires it.

Run from `desktop/`. `security find-identity -v -p codesigning` lists public identities. With exactly one Developer ID Application certificate the [Makefile](../desktop/Makefile) detects `APPLE_SIGNING_IDENTITY` and derives `APPLE_TEAM_ID` from the trailing team ID. Set both explicitly on ambiguity or a nonstandard name. Never export an empty identity. Tauri treats it as an explicit selection. `sign-prereqs` distinguishes an unset identity from a named identity missing in the Keychain. Use the ad hoc or unsigned targets for machines without a certificate.

- `make app-signed` signs the app. `make app-notarized` signs the app and produces a signed, notarized and stapled DMG. CI checks the six Apple inputs below and imports the certificate with `apple-actions/import-codesign-certs@v7` into a temporary keychain before running root `make macos-chan-dmg-notarised`.
- To rotate, generate the replacement privately, update the public identity and check team alignment. Refresh `APPLE_CERTIFICATE_BASE64`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY` and `APPLE_TEAM_ID` in Actions. Import the new `.p12` locally. After verifying it and obtaining removal authority, retire the exact old certificate (`security delete-certificate -c "Developer ID Application: <Old Name> ..."`). Recheck selection. Developer ID rotation alone requires no updater bridge.

### Local notarization setup

The complete `APPLE_ID`, `APPLE_PASSWORD` and `APPLE_TEAM_ID` environment takes precedence. Otherwise configure a Keychain profile using an app-specific password from [Apple Account](https://account.apple.com/) under Sign-In and Security. Never use the iCloud password. Replace the placeholders privately before running the command.

```sh
xcrun notarytool store-credentials chan \
    --apple-id <your-apple-id-email> \
    --team-id <10-char-team-id> \
    --password <app-specific-password>
```

Check presence with `security find-generic-password -s "com.apple.gke.notary.tool" -a chan` without `-g` or `-w`. Test access with `xcrun notarytool history --keychain-profile chan`. Run `make app-notarized` or `NOTARIZE_PROFILE=othername make app-notarized`.

The recipe unsets the three notarization variables for `cargo tauri build --bundles app` to defer submission. [build-dmg.sh](../packaging/desktop/build-dmg.sh) uses dmgbuild and `dmg_settings.py` for headless layout because Finder AppleScript can silently fail. Sign the DMG with `codesign --force --timestamp --sign`, run `xcrun notarytool submit` with the environment credentials or `--keychain-profile chan` and `--wait`, then `xcrun stapler staple`. Verify the app with `codesign -dv --verbose=2` and the DMG with `stapler validate` and `spctl -a -t install -v`. The updater's app is signed. The ticket is stapled to the DMG.

## Windows Authenticode

1. [sign.ps1](../desktop/src-tauri/scripts/windows/sign.ps1) uses SSL.com eSigner directly and via `tauri.windows.conf.json`. Supply all of `ES_USERNAME`, `ES_PASSWORD`, `CREDENTIAL_ID` and `ES_TOTP_SECRET` plus the `CODESIGNTOOL` file and `CODE_SIGN_TOOL_PATH` directory. Partial credentials fail. With none the hook returns 0 unsigned, useful for local `make windows-installer` only.
2. Use the pinned CodeSignTool release and bundled JDK. Check the [SSL.com TLS RSA Root CA 2022](../desktop/src-tauri/scripts/windows/ssl-com-tls-rsa-root-ca-2022.pem) SHA-256 fingerprint against the workflow pin before importing it with that JDK's `keytool`. Require `get_credential_ids` to include `CREDENTIAL_ID` without printing its output. A bad TOTP secret surfaces only at the first signing operation.
3. Sign the CLI, desktop binary, NSIS plugins and installer. For the uninstaller stub `nst*.tmp` the hook signs a sibling `.exe` and copies signed bytes back before embedding. CodeSignTool can return 0 on failure. Require `Get-AuthenticodeSignature` status `Valid` for each exe, dll and msi.
4. Verify `chan.exe`, `chan-desktop.exe` and the installer with both `Get-AuthenticodeSignature` and `signtool verify /pa`. Install silently and verify installed `uninstall.exe` likewise. Wait for uninstall with `_?=<install dir>` and require the [hook](../desktop/src-tauri/windows/installer-hooks.nsh) to remove `HKCU\Software\chan\Chan`. Boot `chan-desktop.exe` headlessly with isolated `chan serve` and check `/api/health`.

## Updater signatures

Three desktop artifact jobs sign four final payloads with minisign. Each must provide `TAURI_SIGNING_PRIVATE_KEY` contents from CI secrets and may supply `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`. Local signing also supports `TAURI_SIGNING_PRIVATE_KEY_PATH`. Ship a detached `.sig` beside every payload. Sign the installer after Authenticode and sign each AppImage itself.

| Target | Release payload |
| --- | --- |
| darwin-aarch64 | `Chan_<v>_aarch64.app.tar.gz` |
| linux-x86_64 | `Chan_<v>_amd64.AppImage` |
| linux-aarch64 | `Chan_<v>_aarch64.AppImage` |
| windows-x86_64 | `Chan_<v>_x64-setup.exe` |

The desktop config supplies product name and pinned version. Release renames the local `Chan_<version>_<arch>.dmg` to `Chan_<version>.dmg` for Homebrew and the site. On prerelease builds Linux deb and RPM go to diagnostic workflow artifacts separately from the AppImage.

Use [updaterPayloads](../web/packages/marketing/scripts/release-assets.mjs) for platform additions. `generate-release-metadata.mjs` produces `https://chan.app/dl/desktop/latest.json` with `version` and `platforms` containing each URL and signature. `collect-release-assets.mjs` reads the tagged macOS floor. [desktop/src-tauri/src/update_floor.rs](../desktop/src-tauri/src/update_floor.rs) refuses updates above the running OS via `minimum_system_version.darwin`.

The app trusts `plugins.updater.pubkey`. Follow the [bridge runbook](../desktop/updater-bridge.md) for inspection, manual signing and rotation. Ship one bridge embedding the new public key and signed by the old key before signing subsequent releases with the new key.
