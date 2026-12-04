# Offline CI in a throwaway macOS VM

Runs a job (a test suite, a build) in a fresh copy of a prepared macOS 27 VM that **has no network device at all**. The host
fetches and verifies everything the job needs beforehand and hands it over on a read-only share; the job hands back its results
on a second, writable share. One VM at a time, no daemon, no accounts, nothing to register with a CI service.

```
host                                        guest (clone of the golden, no NIC)
────                                        ──────────────────────────────────
prepare (your script, networked)  ──inbox──▶  /Volumes/My Shared Files/in   (read-only)
ci-job: cp -c clone, boot, wait               agent.sh → copies in/, runs job.sh
collect regular files, delete clone ◀──out──  /Volumes/My Shared Files/out  (read-write: results, then `done`)
```

## Why this shape

- **No network, so no firewall.** A `ci` bundle is built with no network device (a detached NAT link still starts the host's
  vmnet bridge and, on a Mac that routes, collides with its DNS and DHCP). Untrusted code in a job can't reach the internet,
  the LAN or the host.
- **Copy-on-write clones.** `cp -c` of the golden (an 80 GB sparse disk, ~25 GB used) is instant and costs only what the job
  writes. Each job cold boots (about 45 s), so every job starts from the same state and nothing a job does survives it.
- **The golden is generic, the job is yours.** The guest agent only copies the inbox, runs its `job.sh` and reports the exit
  status. What to run lives in your repo, so changing a test never means rebuilding the VM. Rebuild the golden only for a new
  macOS or tool version (e.g. Node).

## Files

| | |
|---|---|
| `ci-job` | host: lock, clone, boot with the shares, wait (job done / timeout / size limit), stop, collect, delete |
| `guest/agent.sh`, `guest/com.apparition.ci-agent.plist`, `guest/install.sh` | guest: the LaunchAgent that runs the job at login |

`vm run <bundle> --network=off --share-in=DIR --share-out=DIR --ephemeral` (in `../main.swift`) is the primitive: only the `ci`
profile accepts shares, and `--ephemeral` never saves state and always cold boots. The anisette profile is untouched.

## One-time setup of the golden

1. Make the bundle (needs an unlocked-down Mac with Apple silicon, macOS 14+): from `../README.md`, "Profiles: a CI build
   machine": `APPARITION_VM_PROFILE=ci vm create …`, then `vm install`.
2. Boot it with a display and finish Setup Assistant by hand (a local user, **automatic login**, no iCloud, energy settings to
   never sleep): `vm run golden.vm --network=off`.
3. Build the guest directory with `ci/make-guest.sh DEST` (the agent app, `agent.sh`, the LaunchAgent plist, `install.sh`), put
   it in a setup directory as `guest/` next to a `job.sh` that installs your tools under `~/.apparition-ci/tools/<name>` (each
   one's `bin/` goes on the job's PATH), and boot the golden with the setup directory shared in:
   `vm run golden.vm --network=off --share-in=setup-in --share-out=setup-out`. The first time, run
   `/bin/bash "/Volumes/My Shared Files/in/guest/install.sh"` in the guest's Terminal; after that the installed agent runs the
   setup's `job.sh` at login by itself (so a setup that re-runs `guest/install.sh` keeps the agent current).
   vscode-vibrancy-continued's `scripts/selfhosted-macos/` is a worked example (`prepare.sh --setup-golden`).
4. Give the privacy permissions a job needs by running a real job **in the golden** (not through `ci-job`, whose clones are
   thrown away) with a person at the screen: `vm run golden.vm --network=off --share-in=INBOX --share-out=OUT`, and click Allow
   on each prompt. macOS names *Apparition CI Agent* as the app asking (that is why the agent is an app bundle), and Screen
   Recording and App Management (a job that edits another app) are given in System Settings > Privacy & Security. They live in
   the golden's disk, so every clone has them. Then quit every app, make sure none will reopen at login (`defaults -currentHost
   write com.apple.loginwindow TALLogoutSavesState -bool false`), and shut the guest down cleanly from the host with
   `vm control golden.vm shutdown --wait 120` (never kill the runner: that cuts the power, and APFS can lose data). A window
   left open is in every job's screenshots.

## Running a job

```
ci-job --golden golden.vm --runner build/macos-vm/vm --work /path/on/the/same/volume/work \
       --inbox inbox --results results [--timeout 1800] [--out-limit-mb 512] [--keep]
```

`inbox/job.sh` is required. In the guest it runs from a local copy of the inbox with `CI_IN`, `CI_OUT` (write results
here) and `CI_WORK` set. Exit status: the job's own; 124 timed out; 125 `ci-job` or the VM failed; 126 `out` grew past
the limit. `results/status` has `status`, `exit`, `seconds`, `files`; the job's files are in `results/out/`.

Run it in the Mac's logged-in GUI session (a LaunchAgent, or Terminal): the runner is a windowed app. Over SSH, start it
with `sudo launchctl asuser $(id -u) sudo -u $USER -H …`.

## Trust

- The job runs in a VM that cannot reach anything but the two shares. It can read the inbox and write `out`.
- `out` is hostile input. `ci-job` stops the VM first, then copies only regular files (never following links, never
  executing or opening anything), under size limits, into a directory it makes. Don't `open`, render or `source` what comes
  back without checking it. Put `--work` on a volume with room, or a quota'd APFS volume, so a job can't fill the host disk
  between two size polls.
- The inbox is built by *your* prepare step on the host. Keep that script out of the ref under test (copy it from a checkout
  you control), because it runs with the host's network and your user.
- The host's own state: `ci-job` removes any `job.*` it finds under `--work` (left by a crashed run) before it starts.
