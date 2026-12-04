#!/bin/bash
# Assembles the directory a golden VM's setup shares in as guest/: the CI agent app (built here, signed ad hoc), agent.sh, the
# LaunchAgent plist and install.sh. Usage: make-guest.sh DEST   (DEST must not exist)
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
dest=${1:?usage: make-guest.sh DEST}
[ ! -e "$dest" ] || { echo "make-guest: $dest exists" >&2; exit 1; }
app="$dest/Apparition CI Agent.app"
mkdir -p "$app/Contents/MacOS"
xcrun clang -Wall -Wextra -Werror -arch arm64 -mmacosx-version-min=26.0 "$here/guest/ci-agent.c" -o "$app/Contents/MacOS/ci-agent"
cp "$here/guest/Info.plist" "$app/Contents/Info.plist"
codesign --force --sign - "$app"
cp "$here/guest/agent.sh" "$here/guest/com.apparition.ci-agent.plist" "$here/guest/install.sh" "$dest/"
echo "make-guest: $dest"
