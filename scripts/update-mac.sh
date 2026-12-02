#!/usr/bin/env bash
# update-mac.sh
# Pull the latest main, build the macOS app, quit the running copy, replace
# every installed copy with the new build, and open it.
#
# Usage: ./scripts/update-mac.sh [--no-pull]

set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="Link All.app"
BUILT="$REPO/platforms/macos/build/$APP_NAME"
DEST="/Applications/$APP_NAME"
OLD_COPIES=("$DEST" "$HOME/Applications/$APP_NAME")

cd "$REPO"

if [[ "${1:-}" != "--no-pull" ]]; then
    branch="$(git branch --show-current)"
    if [[ "$branch" != "main" ]]; then
        echo "On '$branch', not main. Switch to main or pass --no-pull." >&2
        exit 1
    fi
    echo "▶ Pulling main..."
    git pull --ff-only origin main
fi

echo "▶ Building $(git log -1 --format='%h %s')..."
./scripts/build-macos.sh --release
[[ -d "$BUILT" ]] || { echo "Build did not produce $BUILT" >&2; exit 1; }

echo "▶ Quitting the running copy..."
osascript -e 'tell application "Link All" to quit' >/dev/null 2>&1 || true
for _ in 1 2 3 4 5 6 7 8 9 10; do
    pgrep -f "$APP_NAME/Contents/MacOS/" >/dev/null || break
    sleep 1
done
pkill -f "$APP_NAME/Contents/MacOS/" 2>/dev/null || true

echo "▶ Replacing installed copies..."
for old in "${OLD_COPIES[@]}"; do
    [[ -d "$old" ]] && rm -rf "$old"
done
cp -R "$BUILT" "$DEST"

echo "▶ Opening $DEST"
open "$DEST"
echo "✅ Installed $(defaults read "$DEST/Contents/Info" CFBundleShortVersionString) from $(git log -1 --format=%h)"
