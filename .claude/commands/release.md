---
description: Release Apparition: bump the version, push, build on GitHub Actions, attest, publish and bless the release site
allowed-tools: Bash, Read, Edit, Write, AskUserQuestion
---

You are performing a release of Apparition. The user may give $ARGUMENTS: `major`, `minor` or `patch` (default `patch` when empty or unrecognised). Apparition versions are plain `major.minor.patch` (semver, no pre-release suffix). The release site is `~/Projects/apparition.illixion.com`; releases are signed by the YubiKey.

Follow these steps in order, stopping on any error. Steps marked **USER** need the person at the keyboard; stop there, say what to run, and wait.

## 0. Preconditions

- `gh auth status` must show the account **illixion**; if not, `gh auth switch --account illixion`.
- In `~/Projects/Apparition`: `git status --porcelain` must be empty, and `git fetch origin && git status -sb` must show `main` not behind `origin/main`.
- Before pushing the version commit or tag, run the same dependency preflight as CI: install the pinned `cargo-audit` version (`0.22.2`, recorded in `scripts/audit-dependencies.sh`), then run `scripts/audit-dependencies.sh .`. It checks both lock files are current, every git dependency is pinned, no crate is yanked, and no RustSec advisory is outside `scripts/audit-allow`. If it fails, fix dependencies before starting a release build; don't wait for `publish.py add` to find it after CI finishes.
- For a release with the `macos` part: `xcodebuild -version` on this Mac, or some `/Applications/Xcode*.app`, must be the build `scripts/release-toolchain` names, and the release image must have it too (the macOS job fails when it doesn't). The audit in step 6 rebuilds the macOS files with it. Check now rather than after a 45-minute build.
- For a release with the `app` part, translations must be current. Run `python3 ~/Projects/RAVESDK/scripts/l10n/sync-catalog.py --config l10n.json` (builds the iOS, visionOS and tvOS Release variants, about 5 minutes), then `python3 ~/Projects/RAVESDK/scripts/l10n/check-l10n.py --config l10n.json`. If sync changed the catalogs, or the check lists missing languages:
  - translate the new strings for each language in `l10n.json` with `export-untranslated.py`, then write them in with `import-translations.py` (workflow in `~/Projects/RAVESDK/CLAUDE.md`, "Localization");
  - check the check passes;
  - commit the catalogs before the version bump.

  New strings ship as `needs_review`, which the check reports as a warning and doesn't fail on; mention their count in the report.
- `git log origin/main..main --format='%h %G? %s'` lists unpushed commits. Every one must show `G` (signed). If any is unsigned, stop: this repo's pre-push hook rejects unsigned commits authored as illixion, and signing needs a touch.

## 1. Decide the version

Read the current `MARKETING_VERSION` in `project.yml`. Bump it per $ARGUMENTS. Check the README for a version the release already names (e.g. "from 0.3.3") and use that instead of guessing; if the README and the bump disagree, ask the user.

Show the user the commits since the last tag (`git log v<current>..HEAD --oneline`) and the proposed version. Ask them to confirm it before editing.

## 2. Bump the version

Decide first whether this is a **full** release (every part) or a **partial** one (some of `app`, `macos`, `windows`, `linux`).

- **Full:** set the same version in all four places (match the 0.3.2 release commit, `5f8b2b8`):
  - `project.yml`: `MARKETING_VERSION: "x.y.z"`
  - `desktop/Cargo.toml` and `installer/Cargo.toml`: line 3, `version = "x.y.z"`
  - Refresh the workspace lock file (the root `Cargo.lock`, shared by both) so their entries match: `cargo metadata --format-version 1 >/dev/null` in the repository root. Only the `apparition-desktop` and `apparition-installer` entries should change in the lock diff.

  Check with `git diff`: exactly five lines change.
- **Partial:** an app-only release needs just the `MARKETING_VERSION` bump. Installer parts (`macos`, `windows`, `linux`) require both Cargo versions and their lock entries to match; `project.yml` must match only when building `app`.

Also grep for the old version to catch any other mention, and update docs that say "from <version>" only if they refer to the new release.

## 3. Commit and push the release

- `git add project.yml desktop/Cargo.toml installer/Cargo.toml Cargo.lock`
- Before committing, check the Rust crates build: `(cd installer && cargo check)` and `(cd desktop && cargo check)`. Both must finish with no errors. A broken build here would otherwise only show up after the tag has started the full release, which is how 0.3.3 failed on its first run.
- Commit **signed** in the foreground: `git commit -S`. Subject `Release x.y.z`. The body summarises everything since the last release in plain prose (not a raw list of commit subjects), followed by the `Co-Authored-By` trailer for the model doing the release, as the session's attribution instructions give it (it names the model actually running; never copy a model name from an earlier commit or from this file).
- If signing fails with "agent refused operation", stop. **USER:** run `git commit -S` themselves with the `!` prefix (touch the YubiKey), then continue.
- `git push origin main`.

## 4. Tag and start the build

- **Full release:** `git tag -s vx.y.z -m "Apparition x.y.z"` then `git push origin vx.y.z`. The tag starts the full build (`.github/workflows/release.yml`). Do not also dispatch it.
- **Partial release:** dispatch by hand: `gh workflow run release.yml -R illixion/Apparition -f version=x.y.z -f parts=<list>`, where `<list>` is a comma-separated subset of `app,macos,windows,linux`. The version must already be committed. Step 5 creates the release with `--target` and makes the tag then. A tag build now selects only components whose committed versions match the tag, so an app-only tag no longer tries to build old installers. An explicit dispatch still validates every requested part and fails early on mismatched versions.
- Creating the tag during publication can still start a duplicate build. Cancel that run by its exact id (`gh run list --workflow release.yml`, then `gh run cancel <id>`); do not change a published release to repair a redundant run.
- Get the run id with `gh run list --workflow release.yml -R illixion/Apparition --limit 3`.

Wait for it in the background (`gh run watch <id> -R illixion/Apparition --exit-status --interval 60`, run_in_background). It takes about 45 minutes. Do not poll. If it fails, read the failing job's log (`gh run view <id> --log-failed`), report it, and stop. Never publish an incomplete set of the requested parts.

## 5. Check the build and create the draft release

The release stays a **draft** until it is blessed: a draft is private, and (with immutable releases on) a published release's files and tag can never change, so nothing may go public before every file, including the signature, is on it.

- The artifact name depends on how the run started: `release-vx.y.z` for a tag push (the version carries its `v`), but `release-x.y.z` for a hand-dispatched run (the workflow's `VERSION` is the `version` input as typed, no `v`). Check with `gh api repos/illixion/Apparition/actions/runs/<id>/artifacts` or the run page, then `gh run download <id> -R illixion/Apparition -n <name> -D build/release/x.y.z`.
- A partial run uploads only the files of the parts it built. That is expected; check the set against the parts you asked for.
- When the run built `app`, also download its symbols, named the same way with `dsyms-` in place of `release-`, into their own folder: `gh run download <id> -R illixion/Apparition -n dsyms-<v or no v>x.y.z -D build/dsyms/x.y.z`. Expect one `Apparition-x.y.z-<visionOS|iOS|tvOS>-dSYMs.zip` per IPA. Never put them in `build/release/x.y.z`: `publish.py add` refuses any file that isn't a release file.
- `for f in build/release/x.y.z/Apparition-* build/dsyms/x.y.z/Apparition-*; do gh attestation verify "$f" -R illixion/Apparition; done`. Every file must verify.
- When the run built `app`, keep its symbols on this Mac, so crash reports from this release symbolicate (`apparition crash-reports show`, docs/STORE.md "Symbols for public releases"): `python3 ~/Projects/DebugTrace/Tools/debugtrace-symbolicate import-dsyms build/dsyms/x.y.z/Apparition-*-dSYMs.zip`. Each zip becomes its own set in `~/.local/state/debugtrace/dsyms/`; running it again changes nothing. (`apparition crash-reports import-dsyms` is the same command, once the installed `apparition` is 1.0.0 or newer.)
- Draft the release notes from the commit summary and show them to the user for approval.
- Create the draft, with the symbols as assets too (add `build/dsyms/x.y.z/Apparition-*` after the release files when the run built `app`). Full release, tag pushed: `gh release create vx.y.z build/release/x.y.z/Apparition-* build/dsyms/x.y.z/Apparition-* -R illixion/Apparition --draft --verify-tag --title "Apparition x.y.z" --notes "<approved notes>"`. Partial release, or any run without a tag: the same command with `--target <full sha of the built commit>` in place of `--verify-tag`.
- Download the draft's assets back (`gh release download vx.y.z -R illixion/Apparition -D <empty dir>`, which works for a draft) and check each file's `sha256sum` against the build's. Once published the files can't be replaced, so a wrong upload is found here or not at all.

## 6. Bless, then publish

In `~/Projects/apparition.illixion.com` (check `git status` is clean and `git pull` is current):

- **Installers-only partial release** (no `app` part): `scripts/publish.py add` refuses a folder with no IPA (`no Apparition-<version>-<platform>.ipa`). Stop and ask the user before going further; the site script needs a change first.
- Run the script with `python3`, not directly: `scripts/publish.py` is committed without its executable bit, so `scripts/publish.py` fails with "Permission denied". `python3 scripts/publish.py add x.y.z ../Apparition/build/release/x.y.z --url-base https://github.com/illixion/Apparition/releases/download/vx.y.z --notes "<approved notes>"`. This hashes the files, runs the audit (below), then calls `scripts/bless.sh`, which signs `SHA256SUMS` with the YubiKey.
- **The audit** (`~/Projects/Apparition/scripts/audit-release.sh`, about 10 minutes; `add` runs it and signs nothing unless it passes). It takes the commit from GitHub's attestations of the files and audits that commit's dependencies: lock files current, every crate from crates.io or a pinned git commit, nothing yanked, and no RustSec advisory beyond `scripts/audit-allow`. Then it rebuilds the macOS files (the `macos-universal` installer and the VM's programs) from that commit, from nothing, and requires CI's contents. It needs `cargo-audit` at the version the script names, and the Xcode build `scripts/release-toolchain` names installed as some `/Applications/Xcode*.app`. Run it alone first if you like: `scripts/audit-release.sh x.y.z build/release/x.y.z` from the Apparition repo.
  - **A new advisory** should already have failed the preflight before the tag started CI. If it appears only after the build began, don't sign: fix it with a dependency update in a new release if one exists; otherwise ask the user whether to add it to `scripts/audit-allow` with the reason it doesn't reach Apparition. Never add one on your own: the allowlist is the user's call.
  - **The macOS files differ** fails it. Do not sign. Report the differing entries and the evidence folder the audit prints. It keeps the attested and rebuilt archives and the logs under `build/release-audits` automatically. The comparison identifies differences confined to Mach-O UUIDs or signatures, which still fail the audit.
- The YubiKey needs a PIN and a touch, and runs in the foreground with `--gpg-agent` (the plain agent path is refused for the YubiKey). If it does not respond (no prompt, timeout, or agent error), stop and pause: tell the user to touch the YubiKey or run the command with the `!` prefix, then wait for their reply before retrying. Do not fall back to any other key.
- Add the signed manifest to the draft: `gh release upload vx.y.z Website/releases/x.y.z/SHA256SUMS Website/releases/x.y.z/SHA256SUMS.sig -R illixion/Apparition` (run from the site repo). Without `--clobber`: an existing file with that name is an error to look at. This is also what the desktop app's updater reads: it asks apps.illixion.com, which redirects `/apparition/latest/SHA256SUMS(.sig)` to GitHub's `releases/latest/download/`, so it sees the release once it is published (a draft is invisible to it). An app-only release's manifest lists no installers, so the desktop app is offered nothing from it.
- **Immutable releases.** Check `gh api repos/illixion/Apparition/immutable-releases`. If `enabled` is false and the user wants it on, **USER:** turn it on (Settings > General > Releases, or ask) before the next step, since it only applies to releases published afterwards. Do not turn it on yourself.
- Publish: `gh release edit vx.y.z -R illixion/Apparition --draft=false`. From here nothing on the release can change, so stop and ask the user first if anything above was off.
- Then `python3 scripts/publish.py verify x.y.z --download`, from the site repo. Every URL must serve its signed file; it can only work now, because a draft's URLs aren't public.
- `git add -A && git commit -m "List Apparition x.y.z"`, signed, then `git push`. Updating the website is automatic: the push deploys it, so do not ask first.

## 7. Report

Give the user: the release URL, the site URL, the release commit SHA and branch, and anything left open. Remind them: the Apparition repo is not pushed beyond `main` plus the tag, and the `apparition.illixion.com` push deploys the site.
