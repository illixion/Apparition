#!/bin/bash
# Run once inside the golden VM, as the CI user, from the share: /bin/bash "/Volumes/My Shared Files/in/guest/install.sh"
# Installs the agent as a LaunchAgent that runs at every login (a job VM auto-logs in at boot).
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
dest="$HOME/.apparition-ci"
mkdir -p "$dest" "$HOME/Library/LaunchAgents"
install -m 755 "$here/agent.sh" "$dest/agent.sh"
rm -rf "$dest/Apparition CI Agent.app"
ditto "$here/Apparition CI Agent.app" "$dest/Apparition CI Agent.app"
sed "s#__HOME__#$HOME#g" "$here/com.apparition.ci-agent.plist" > "$HOME/Library/LaunchAgents/com.apparition.ci-agent.plist"
echo "installed: $dest/agent.sh and the com.apparition.ci-agent LaunchAgent (runs at the next login)"
