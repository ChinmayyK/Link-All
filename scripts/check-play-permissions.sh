#!/usr/bin/env bash
# check-play-permissions.sh — fail if the Google Play build asks for a
# permission that is not on the list declared to Play Console.
#
# The merged manifest includes what libraries add, so a new dependency that
# pulls in (say) READ_CONTACTS shows up here before it reaches a review.
#
# Usage: scripts/check-play-permissions.sh   (builds the manifest if needed)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT/platforms/android"
./gradlew :app:processPlayDebugManifest -q -PskipNativeCheck >/dev/null

MANIFEST="$(find app/build/intermediates/merged_manifests/playDebug -name AndroidManifest.xml | head -1)"
[ -n "$MANIFEST" ] || { echo "merged play manifest not found" >&2; exit 2; }

ALLOWED='
android.permission.ACCESS_NETWORK_STATE
android.permission.ACCESS_WIFI_STATE
android.permission.CHANGE_NETWORK_STATE
android.permission.CHANGE_WIFI_MULTICAST_STATE
android.permission.FOREGROUND_SERVICE
android.permission.FOREGROUND_SERVICE_CONNECTED_DEVICE
android.permission.INTERNET
android.permission.MODIFY_AUDIO_SETTINGS
android.permission.POST_NOTIFICATIONS
android.permission.READ_PHONE_STATE
android.permission.RECEIVE_BOOT_COMPLETED
android.permission.VIBRATE
android.permission.WAKE_LOCK
app.linkall.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION
'

found="$(grep -o 'uses-permission[^/]*android:name="[^"]*"' "$MANIFEST" | sed 's/.*name="//; s/"$//' | sort -u)"
extra="$(comm -23 <(printf '%s\n' "$found") <(printf '%s' "$ALLOWED" | sed '/^$/d' | sort -u))"
if [ -n "$extra" ]; then
    echo "The play build asks for permissions that are not declared to Google Play:" >&2
    printf '  %s\n' $extra >&2
    echo "Remove them (tools:node=\"remove\" in src/play/AndroidManifest.xml) or declare them in docs/store/google-play.md and here." >&2
    exit 1
fi
echo "play permissions: $(printf '%s\n' "$found" | wc -l | tr -d ' ') permissions, all declared"
