---
name: archive-round
description: >-
  Move a finished round's raw data out of the chan checkout's dev/ tree
  into the chan-dev archive, sanitizing machine paths and identity before
  it becomes public history.
when_to_use: >-
  At round close, when asked to move a team's raw data, journals, tasks,
  or reports to chan-dev, or before committing anything there.
---

# Archive a round in chan-dev

Treat the separate `../chan-dev` repository as public history. The source checkout ignores `dev/`. Its Git status cannot establish what is safe to transfer. Sanitize before the first archive commit. A later cleanup leaves the original in history.

## Prepare an add-only transfer

1. Inspect destination ignore rules and the existing release directory. Copy release evidence to `releases/<version>/` and unrelated investigations to `lost-and-found/`. Never overwrite records or change conclusions. Read both copies on collision and keep distinct names for later source material and hand-edited archive versions. Continue screenshot numbering and fix references.
2. Exclude credentials even when ignored. Leave installers, packages, archives, bytecode, PDFs, video and audio in `dev/`. Record omissions by safe name, size and SHA-256 in a manifest under `lost-and-found/`. Keep cited screenshots only after inspecting visible content and metadata for private data.
3. Sanitize every copied file and filename, including briefs, config, tasks, journals, logs and manifests. Match complete paths and names, longest specific prefix first. Apply the following substitutions before staging.
4. Repair relative links at the new depth. Write source references as backticked `<chan-source>/...`. Preserve examples of link syntax such as `[x](x.md)`.

### Substitutions

- Replace the actual chan source root with `<chan-source>` and the parent of sibling checkouts with `<checkout-root>`, retaining e.g. `<checkout-root>/chan-<worktree>`.
- Replace other home prefixes with literal `$HOME`, including macOS homes. Account for digits, punctuation and uppercase letters in usernames.
- Replace maintainer names and personal addresses with `@@Alex`, Apple signing identities with `<signing-identity>` and team IDs with `<apple-team-id>`.

## Verify the archive index

In the destination clone, confirm `git config --local user.email` is the ID-based noreply address. Clones do not inherit local settings. Verify effective author and committer too. Start with a clean index and stage only the reviewed paths. Supply `identifiers` locally as a nonempty extended regular expression of correctly escaped literal alternatives for real private paths, names, emails, signing identities and team IDs. Do not record it or enable shell tracing. Run the check in a private subprocess from the archive root.

```bash
: "${identifiers:?supply escaped local identifiers}"
private_pattern="/(home|Users)/[^/[:space:]]+|($identifiers)"
git diff --cached --name-status -z || exit 1
if git grep --cached -a -l -z -E -e "$private_pattern" --; then
    echo "Private data matches in index. Stop." >&2
    exit 1
else
    rc=$?
    [ "$rc" -eq 1 ] || exit "$rc"
fi
git diff --cached --no-ext-diff --no-textconv || exit 1
```

Inspect the NUL-delimited names and statuses locally, including extensions, modes and unexpected edits. Reject secrets, `.env`, `.exe`, `.pdf`, `.pyc`, `.DS_Store` and other excluded material. The scan prints paths only. Exit 0 means hits, 1 means none and any higher status means the check failed. Read the staged diff and inspect staged image bytes visually and for metadata. A clean working copy can hide an unsafe staged blob. Resolve every finding, restage and repeat before committing exactly the reviewed content with authorization.
