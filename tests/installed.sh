#!/bin/bash
# Tries what an installer for Windows puts there, and that it takes all of it
# away again. In Git Bash on Windows:
#   tests/installed.sh ./soundcheck-setup.exe target/packages/start-test.exe
# The second is tests/start.rs, ready to run. `make ci.exe` builds both, and
# the Packages workflow runs this on what that built.
set -euo pipefail

# Git Bash would take /S for a path.
export MSYS_NO_PATHCONV=1
setup=$1
start=$2
app=$(cygpath -m "$LOCALAPPDATA")/soundcheck

die() {
	echo "$1" >&2
	exit 1
}

[ ! -e "$app" ] || die "soundcheck is installed here, and this would remove it"

echo "installing it"
"$setup" /S /NS

echo "starting it with a file"
SOUNDCHECK_EXE="$app/soundcheck.exe" "$start" --nocapture

echo "removing it"
"$app/uninstall.exe" /S
for _ in $(seq 60); do
	[ -e "$app" ] || exit 0
	sleep 0.5
done
die "this is left behind: $(ls "$app")"
