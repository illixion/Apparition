#!/bin/bash
# The guest half of ci-job, started at login by the LaunchAgent com.apparition.ci-agent (install.sh). It is generic: it
# knows nothing about any project. It waits for the two shares ci-job attaches, copies the read-only `in` share to local
# disk, runs its job.sh and reports the exit status in out/done. What the job does is up to job.sh.
#
# job.sh runs with: CI_IN (the copy of the share, also the working directory), CI_OUT (the writable share: put results
# there), CI_WORK (a scratch directory), and PATH=the bin/ of each ~/.apparition-ci/tools/<name> and then /usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin.
set -u
base="/Volumes/My Shared Files"

# The shares are mounted by macOS a little after login.
for _ in $(seq 1 240); do
    [ -f "$base/in/job.sh" ] && [ -d "$base/out" ] && break
    sleep 1
done
out="$base/out"
if [ ! -f "$base/in/job.sh" ] || [ ! -d "$out" ]; then
    echo "ci-agent: the shares never appeared under $base" >&2
    [ -d "$out" ] && { echo 125 > "$out/done.tmp"; mv "$out/done.tmp" "$out/done"; }
    exit 1
fi

work="$HOME/ci-work"
rm -rf "$work"
mkdir -p "$work/scratch"
# The share cannot carry extended attributes on symlinks (ELOOP), so none are copied: ship signed bundles as a tar.
if ! ditto --noextattr --norsrc --noqtn "$base/in" "$work/in"; then
    echo "ci-agent: copying the in share failed" > "$out/agent.log"
    echo 125 > "$out/done.tmp"; mv "$out/done.tmp" "$out/done"
    exit 1
fi

# Every tool the golden's setup put under ~/.apparition-ci/tools/<name> comes first on PATH, ahead of the system's.
path=
for bin in "$HOME"/.apparition-ci/tools/*/bin; do [ -d "$bin" ] && path="$path$bin:"; done
export PATH="$path/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export CI_IN="$work/in" CI_OUT="$out" CI_WORK="$work/scratch"
cd "$work/in" || exit 1
/bin/bash ./job.sh > "$out/job.log" 2>&1
code=$?
# done appears whole or not at all.
echo "$code" > "$out/done.tmp"
mv "$out/done.tmp" "$out/done"
# Nothing of the job stays in the VM image (a golden run by hand for setup would otherwise keep it).
rm -rf "$work"
