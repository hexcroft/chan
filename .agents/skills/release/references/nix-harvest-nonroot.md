# Harvest fixed outputs as a non-root guest user

Use this route when the [release harvest](../SKILL.md#nix-hashes-on-a-host-without-nix-sdme) must stay off the host and run unprivileged. Launch a disposable Ubuntu sdme guest under the shared heavy-job guard. Require explicit `--cpus` and `--memory` limits (at least 2 CPUs and 6 GiB available), `--storage btrfs` and adequate store space. Verify the limits before building.

Install `nix-bin` and `nix-setup-systemd`. Have root create a real `/nix` owned by the build user. A store under the user's home can make the builder's bash inaccessible. Run as that non-root user in a clean scratch copy of the intended tracked inputs. Keep logs outside the tree. Use `NIX_REMOTE=local` to avoid the daemon and export these settings.

```sh
export NIX_REMOTE=local
export NIX_CONFIG='experimental-features = nix-command flakes
max-jobs = 2
cores = 2
sandbox = true'
```

Set `tree` to the absolute scratch path. Force only the field under test in both derivations to an intentionally wrong, well-formed hash. Run the probes separately. Record each status and full output. Apply the verified npm result in scratch before preparing the cargo probe.

```sh
timeout -s TERM -k 30s 1800s nix build --no-link --max-jobs 2 --cores 2 "path:$tree#chan.npmDeps"
```

```sh
timeout -s TERM -k 30s 1800s nix build --no-link --max-jobs 2 --cores 2 "path:$tree#chan.cargoDeps.vendorStaging"
```

Require a recorded failing build with exactly one expected fixed-output mismatch per probe (`-npm-deps` then `-vendor-staging`), no other error, and `got:` distinct from `specified:`. On failed cap or store preflight, timeout, missing evidence or any other result, stop and report to the owner. Take no pin and do not switch to the host.

Verify lock identities and guest cleanup. Apply both npm fields and run `make nix-hash-pin CARGO_HASH=sha256-...` for the cargo result followed by `make nix-hash-check` as in the release procedure.
